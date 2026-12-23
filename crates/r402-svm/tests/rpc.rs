//! Bounded JSON-RPC client behaviour against a local HTTP server.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::excessive_nesting,
    clippy::shadow_unrelated,
    clippy::let_underscore_must_use,
    reason = "test assertions and builders"
)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use r402_core::entropy::Entropy;
use r402_core::error::{Fault, FaultKind};
use r402_core::time::Sleeper;
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::provider::{ChainError, Commitment, InnerInstruction, Provider};
use r402_svm::rpc::{RpcClient, RpcConfig};
use r402_transport::{Endpoint as RpcEndpoint, ReqwestTransport};
use serde_json::{Value, json};
use solana_hash::Hash;
use solana_signature::Signature;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> r402_core::BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct FixedEntropy([u8; 4]);

impl Entropy for FixedEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        out.copy_from_slice(&self.0[..out.len()]);
        Ok(())
    }
}

struct FailingEntropy;

impl Entropy for FailingEntropy {
    fn fill(&self, _out: &mut [u8]) -> Result<(), Fault> {
        Err(Fault::bare(FaultKind::Randomness))
    }
}

#[derive(Default)]
struct RecordingSleeper {
    durations: Mutex<Vec<Duration>>,
}

impl RecordingSleeper {
    fn durations(&self) -> Vec<Duration> {
        self.durations.lock().unwrap().clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> r402_core::BoxFuture<'_, ()> {
        self.durations.lock().unwrap().push(duration);
        Box::pin(async {})
    }
}

fn transport() -> Arc<ReqwestTransport> {
    Arc::new(ReqwestTransport::new().unwrap())
}

fn default_config() -> RpcConfig {
    RpcConfig {
        timeout: Duration::from_secs(10),
        read_retries: 2,
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(TokioSleeper),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

/// Genesis hash text the stub servers answer; its first 32 characters are
/// the devnet CAIP-2 reference, so the client gate verifies against it.
const GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1111111111111";

#[derive(Clone)]
enum Reply {
    Json(Value),
    Status(u16),
    Hang,
    Chunked,
    RpcError(i64),
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server(handler: impl Fn(usize, Value) -> Reply + Send + Sync + 'static) -> Server {
    server_impl(GENESIS.to_owned(), handler).await
}

async fn server_impl(
    genesis: String,
    handler: impl Fn(usize, Value) -> Reply + Send + Sync + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let seen = Arc::clone(&seen);
            let handler = Arc::clone(&handler);
            let genesis = genesis.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                    if head.len() > 16_384 {
                        return;
                    }
                }
                let text = String::from_utf8_lossy(&head);
                let length = text
                    .split("\r\n")
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .or_else(|| {
                        text.split("\r\n")
                            .find_map(|line| line.strip_prefix("Content-Length: "))
                    })
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0_u8; length];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let method = json
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let is_genesis = method == "getGenesisHash";
                let count = {
                    let mut requests = seen.lock().unwrap();
                    requests.push(method);
                    requests.iter().filter(|m| *m != "getGenesisHash").count()
                };
                let reply = if is_genesis {
                    Reply::Json(json!(genesis))
                } else {
                    handler(count, json)
                };
                match reply {
                    Reply::Json(value) => {
                        let body =
                            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":value}))
                                .unwrap();
                        write_response(&mut socket, 200, &body).await;
                    }
                    Reply::Status(status) => {
                        write_response(&mut socket, status, b"error").await;
                    }
                    Reply::Hang => {
                        std::future::pending::<()>().await;
                    }
                    Reply::RpcError(code) => {
                        let body = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"error":{"code":code,"message":"hidden"}})).unwrap();
                        write_response(&mut socket, 200, &body).await;
                    }
                    Reply::Chunked => {
                        let payload = vec![b'x'; 2_048];
                        let head = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();
                        let mut out = head;
                        out.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
                        out.extend_from_slice(&payload);
                        out.extend_from_slice(b"\r\n0\r\n\r\n");
                        let _ = socket.write_all(&out).await;
                    }
                }
            });
        }
    });
    Server {
        url: format!("http://{address}"),
        requests,
        task,
    }
}

async fn write_response(socket: &mut tokio::net::TcpStream, status: u16, body: &[u8]) {
    let reason = if status == 200 { "OK" } else { "Error" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body).await;
}

fn client(server: &Server) -> RpcClient {
    client_with_response_cap(server, 1_024)
}

fn client_with_response_cap(server: &Server, max_response_bytes: usize) -> RpcClient {
    RpcClient::new(
        &SOLANA_DEVNET.parse().unwrap(),
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 2,
            max_response_bytes,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap()
}

fn requests(server: &Server) -> Vec<String> {
    server.requests.lock().unwrap().clone()
}

fn result_handler(value: Value) -> impl Fn(usize, Value) -> Reply + Clone {
    move |_, _| Reply::Json(value.clone())
}

#[tokio::test]
async fn provider_methods_parse_json_rpc_results() {
    let owner = solana_address::Address::new_from_array([8; 32]);
    let hash = Hash::new_from_array([3; 32]);
    let signature = Signature::from([4; 64]);
    let server = server(move |_, request| {
        match request.get("method").and_then(Value::as_str).unwrap() {
            "getAccountInfo" => Reply::Json(json!({"value":{"owner":owner.to_string(),"lamports":7,"data":[base64::engine::general_purpose::STANDARD.encode([9,8]),"base64"]}})),
            "getLatestBlockhash" => Reply::Json(json!({"value":{"blockhash":hash.to_string(),"lastValidBlockHeight":44}})),
            "getBlockHeight" => Reply::Json(json!(55)),
            "simulateTransaction" => Reply::Json(json!({"value":{"unitsConsumed":1,"err":{"InstructionError":[2,{"Custom":1}]}}})),
            "getSignatureStatuses" => Reply::Json(json!({"value":[{"slot":7,"confirmationStatus":"finalized","err":null}]})),
            _ => Reply::Status(500),
        }
    })
    .await;
    let client = client(&server);
    let account = client
        .account(&solana_address::Address::new_from_array([8; 32]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.lamports, 7);
    assert_eq!(account.data, vec![9, 8]);
    let latest = client.latest_blockhash().await.unwrap();
    assert_eq!(latest.last_valid_block_height, 44);
    assert_eq!(
        client.block_height(Commitment::Finalized).await.unwrap(),
        55
    );
    assert_eq!(
        client.simulate(b"tx", false, false).await.unwrap().error,
        Some(ChainError::InstructionError {
            index: 2,
            custom: Some(1)
        })
    );
    let status = client.signature_status(&signature).await.unwrap().unwrap();
    assert_eq!(status.commitment, Commitment::Finalized);
    assert_eq!(
        requests(&server),
        vec![
            "getGenesisHash",
            "getAccountInfo",
            "getLatestBlockhash",
            "getBlockHeight",
            "simulateTransaction",
            "getSignatureStatuses"
        ]
    );
}

async fn simulation_error(err: Value) -> ChainError {
    let server = server(result_handler(
        json!({"value":{"unitsConsumed":1,"err":err}}),
    ))
    .await;
    client(&server)
        .simulate(b"tx", false, false)
        .await
        .unwrap()
        .error
        .unwrap()
}

#[tokio::test]
async fn transaction_error_json_maps_to_chain_error() {
    assert_eq!(
        simulation_error(json!("BlockhashNotFound")).await,
        ChainError::BlockhashNotFound
    );
    assert_eq!(
        simulation_error(json!("AlreadyProcessed")).await,
        ChainError::AlreadyProcessed
    );
    assert_eq!(
        simulation_error(json!("InsufficientFundsForFee")).await,
        ChainError::InsufficientFundsForFee
    );
    assert_eq!(
        simulation_error(json!({"Unknown":[]})).await,
        ChainError::Other
    );
}

/// req: SCHEME-EXACT-SVM-146
#[tokio::test]
async fn simulate_with_inner_instructions_sends_exact_request() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    let server = server(move |_, request| {
        seen.lock().unwrap().push(request);
        Reply::Json(json!({"value":{"unitsConsumed":1,"err":null,"innerInstructions":[]}}))
    })
    .await;
    let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
    assert_eq!(simulation.inner_instructions, Some(Vec::new()));
    let requests = captured.lock().unwrap().clone();
    let simulate = requests
        .iter()
        .find(|request| {
            request.get("method").and_then(Value::as_str) == Some("simulateTransaction")
        })
        .unwrap();
    assert_eq!(
        simulate.get("params").unwrap(),
        &json!([
            base64::engine::general_purpose::STANDARD.encode(b"tx"),
            {
                "encoding":"base64",
                "sigVerify":false,
                "replaceRecentBlockhash":false,
                "commitment":"processed",
                "innerInstructions":true
            }
        ])
    );
}

/// req: SCHEME-EXACT-SVM-147
#[tokio::test]
async fn compiled_inner_instructions_normalize() {
    let data = [12, 7, 0, 0, 0, 0, 0, 0, 0, 6];
    let encoded_data = bs58::encode(data).into_string();
    let server = server(result_handler(json!({
        "value":{
            "unitsConsumed":1,"err":null,
            "innerInstructions":[{
                "index":3,
                "instructions":[{
                    "programIdIndex":9,
                    "accounts":[0,1,2,3],
                    "data":encoded_data,
                    "stackHeight":2
                }]
            }]
        }
    })))
    .await;
    let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
    let groups = simulation.inner_instructions.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].index, 3);
    assert_eq!(
        groups[0].instructions[0],
        InnerInstruction::Compiled {
            program_id_index: 9,
            accounts: vec![0, 1, 2, 3],
            data: data.to_vec(),
        }
    );
}

/// req: SCHEME-EXACT-SVM-147
#[tokio::test]
async fn json_parsed_transfer_checked_normalizes() {
    let mint = solana_address::Address::new_from_array([21; 32]);
    let destination = solana_address::Address::new_from_array([22; 32]);
    let authority = solana_address::Address::new_from_array([23; 32]);
    let source = solana_address::Address::new_from_array([24; 32]);
    let server = server(result_handler(json!({
        "value":{
            "unitsConsumed":1,"err":null,
            "innerInstructions":[{
                "index":1,
                "instructions":[{
                    "program":"spl-token",
                    "programId":r402_svm::programs::TOKEN_PROGRAM.to_string(),
                    "parsed":{
                        "type":"transferChecked",
                        "info":{
                            "source":source.to_string(),
                            "mint":mint.to_string(),
                            "destination":destination.to_string(),
                            "authority":authority.to_string(),
                            "tokenAmount":{"amount":"12345","decimals":6}
                        }
                    },
                    "stackHeight":2
                }]
            }]
        }
    })))
    .await;
    let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
    let groups = simulation.inner_instructions.unwrap();
    let InnerInstruction::Parsed {
        program_id,
        accounts,
        transfer_checked,
    } = &groups[0].instructions[0]
    else {
        panic!("expected parsed instruction");
    };
    assert_eq!(*program_id, Some(r402_svm::programs::TOKEN_PROGRAM));
    let transfer = transfer_checked.unwrap();
    assert_eq!(transfer.amount, 12_345);
    assert_eq!(transfer.mint, mint);
    assert_eq!(transfer.destination, destination);
    assert_eq!(transfer.authority, authority);
    for address in [source, mint, destination, authority] {
        assert!(accounts.contains(&address));
    }
}

#[tokio::test]
async fn json_parsed_multisig_transfer_checked_normalizes() {
    let mint = solana_address::Address::new_from_array([21; 32]);
    let destination = solana_address::Address::new_from_array([22; 32]);
    let multisig = solana_address::Address::new_from_array([23; 32]);
    let signer = solana_address::Address::new_from_array([24; 32]);
    let server = server(result_handler(json!({
        "value":{
            "unitsConsumed":1,"err":null,
            "innerInstructions":[{
                "index":1,
                "instructions":[{
                    "program":"spl-token",
                    "programId":r402_svm::programs::TOKEN_PROGRAM.to_string(),
                    "parsed":{
                        "type":"transferChecked",
                        "info":{
                            "source":solana_address::Address::new_from_array([25; 32]).to_string(),
                            "mint":mint.to_string(),
                            "destination":destination.to_string(),
                            "multisigAuthority":multisig.to_string(),
                            "signers":[signer.to_string()],
                            "tokenAmount":{"amount":"12345","decimals":6}
                        }
                    },
                    "stackHeight":2
                }]
            }]
        }
    })))
    .await;
    let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
    let groups = simulation.inner_instructions.unwrap();
    let InnerInstruction::Parsed {
        accounts,
        transfer_checked,
        ..
    } = &groups[0].instructions[0]
    else {
        panic!("expected parsed instruction");
    };
    assert_eq!(transfer_checked.unwrap().authority, multisig);
    assert!(accounts.contains(&multisig));
    assert!(accounts.contains(&signer));
}

#[tokio::test]
async fn parsed_instruction_without_program_id_is_malformed() {
    let server = server(result_handler(json!({
        "value":{
            "unitsConsumed":1,"err":null,
            "innerInstructions":[{
                "index":1,
                "instructions":[{
                    "program":"spl-token",
                    "parsed":{"type":"other","info":{"wallet":solana_address::Address::new_from_array([25; 32]).to_string()}},
                    "stackHeight":2
                }]
            }]
        }
    })))
    .await;
    assert!(client(&server).simulate(b"tx", false, true).await.is_err());
}

#[tokio::test]
async fn scalar_and_partially_decoded_json_parsed_entries_normalize() {
    let wrapper = solana_address::Address::new_from_array([26; 32]);
    let first_account = solana_address::Address::new_from_array([27; 32]);
    let second_account = solana_address::Address::new_from_array([28; 32]);
    let server = server(result_handler(json!({
        "value":{
            "unitsConsumed":1,"err":null,
            "innerInstructions":[{
                "index":1,
                "instructions":[
                    {
                        "program":"spl-memo",
                        "programId":r402_svm::programs::MEMO_PROGRAM.to_string(),
                        "parsed":"invoice-1",
                        "stackHeight":2
                    },
                    {
                        "programId":wrapper.to_string(),
                        "accounts":[first_account.to_string(),first_account.to_string(),second_account.to_string()],
                        "data":bs58::encode([9,8]).into_string(),
                        "stackHeight":2
                    }
                ]
            }]
        }
    })))
    .await;
    let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
    let groups = simulation.inner_instructions.unwrap();
    assert_eq!(
        groups[0].instructions[0],
        InnerInstruction::Parsed {
            program_id: Some(r402_svm::programs::MEMO_PROGRAM),
            accounts: Vec::new(),
            transfer_checked: None,
        }
    );
    assert_eq!(
        groups[0].instructions[1],
        InnerInstruction::Resolved {
            program_id: wrapper,
            accounts: vec![first_account, first_account, second_account],
            data: vec![9, 8],
        }
    );
}

#[tokio::test]
async fn absent_or_null_inner_instructions_stay_unavailable() {
    let server = server(move |count, _| {
        if count == 1 {
            Reply::Json(json!({"value":{"unitsConsumed":1,"err":null}}))
        } else {
            Reply::Json(json!({"value":{"unitsConsumed":1,"err":null,"innerInstructions":null}}))
        }
    })
    .await;
    for _ in 0..2 {
        let simulation = client(&server).simulate(b"tx", false, true).await.unwrap();
        assert_eq!(simulation.inner_instructions, None);
    }
}

#[tokio::test]
async fn malformed_inner_instruction_shapes_are_faults() {
    for inner in [
        json!({}),
        json!([{"index":-1,"instructions":[]}]),
        json!([{"index":256,"instructions":[]}]),
        json!([{"index":0,"instructions":[]},{"index":0,"instructions":[]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":0,"accounts":[],"data":"not base58!"}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":-1,"accounts":[],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":256,"accounts":[],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":0,"accounts":[-1],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":0,"accounts":[256],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":0,"data":""}]}]),
        json!([{"index":0,"instructions":[{"programIdIndex":0,"accounts":[]}]}]),
        json!([{"index":0,"instructions":[{"programId":7,"parsed":{"type":"other","info":{}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"not an address","parsed":{"type":"other","info":{}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":7,"info":{}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":"other"}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":"other","info":[]}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","programIdIndex":0,"parsed":{"type":"other","info":{}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":"memo","accounts":[]}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","programIdIndex":0,"accounts":[],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","accounts":["not an address"],"data":""}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","accounts":[],"data":"not base58!"}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":"transferChecked","info":{"mint":"11111111111111111111111111111111"}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":"transferChecked","info":{"mint":"11111111111111111111111111111111","destination":"11111111111111111111111111111111","owner":"11111111111111111111111111111111","tokenAmount":{"amount":"1"}}}}]}]),
        json!([{"index":0,"instructions":[{"programId":"11111111111111111111111111111111","parsed":{"type":"transferChecked","info":{"mint":"11111111111111111111111111111111","destination":"11111111111111111111111111111111","authority":"11111111111111111111111111111111","multisigAuthority":"11111111111111111111111111111111","tokenAmount":{"amount":"1"}}}}]}]),
    ] {
        let server = server(result_handler(
            json!({"value":{"unitsConsumed":1,"err":null,"innerInstructions":inner}}),
        ))
        .await;
        assert!(client(&server).simulate(b"tx", false, true).await.is_err());
    }
}

fn confirmed_result(encoded: &str, meta: &Value) -> Value {
    json!({
        "slot":7,
        "transaction":[encoded,"base64"],
        "meta":meta,
        "blockTime":1
    })
}

#[tokio::test]
async fn confirmed_transaction_normalizes_evidence_and_request() {
    let ctx = common::Ctx::new();
    let writable = solana_address::Address::new_from_array([31; 32]);
    let readonly = solana_address::Address::new_from_array([32; 32]);
    let memo = solana_transaction::Instruction {
        program_id: r402_svm::programs::MEMO_PROGRAM,
        accounts: vec![
            solana_transaction::AccountMeta::new(writable, false),
            solana_transaction::AccountMeta::new_readonly(readonly, false),
        ],
        data: b"memo".to_vec(),
    };
    let lookup = solana_message::AddressLookupTableAccount {
        key: solana_address::Address::new_from_array([30; 32]),
        addresses: vec![writable, readonly],
    };
    let message = solana_message::v0::Message::try_compile(
        &ctx.fee_address(),
        &[ctx.transfer(ctx.amount, ctx.decimals), memo],
        &[lookup],
        ctx.hash.clone(),
    )
    .unwrap();
    let lookups = message.address_table_lookups.as_slice();
    assert_eq!(lookups[0].writable_indexes.len(), 1);
    assert_eq!(lookups[0].readonly_indexes.len(), 1);
    let transaction = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::V0(message),
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&transaction).unwrap());
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    let result = confirmed_result(
        &encoded,
        &json!({
            "unitsConsumed":1,"err":null,
            "loadedAddresses":{"writable":[writable.to_string()],"readonly":[readonly.to_string()]},
            "innerInstructions":[],
            "preTokenBalances":[{
                "accountIndex":0,
                "mint":ctx.mint.to_string(),
                "owner":ctx.payer_address().to_string(),
                "programId":r402_svm::programs::TOKEN_PROGRAM.to_string(),
                "uiTokenAmount":{"amount":"99","decimals":6}
            }],
            "postTokenBalances":[]
        }),
    );
    let server = server(move |_, request| {
        seen.lock().unwrap().push(request);
        Reply::Json(result.clone())
    })
    .await;
    let signature = transaction.signatures[0];
    let evidence = client_with_response_cap(&server, 16_384)
        .confirmed_transaction(&signature, Commitment::Confirmed)
        .await
        .unwrap()
        .unwrap();
    let mut expected_keys = transaction.message.static_account_keys().to_vec();
    expected_keys.extend([writable, readonly]);
    assert_eq!(evidence.account_keys, expected_keys);
    assert_eq!(evidence.inner_instructions, Some(Vec::new()));
    let pre = evidence.pre_token_balances.unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0].account_index, 0);
    assert_eq!(pre[0].mint, ctx.mint);
    assert_eq!(pre[0].owner, Some(ctx.payer_address()));
    assert_eq!(pre[0].program, Some(r402_svm::programs::TOKEN_PROGRAM));
    assert_eq!(pre[0].amount, 99);
    assert_eq!(evidence.post_token_balances, Some(Vec::new()));

    let requests = captured.lock().unwrap().clone();
    let get_transaction = requests
        .iter()
        .find(|request| request.get("method").and_then(Value::as_str) == Some("getTransaction"))
        .unwrap();
    assert_eq!(
        get_transaction.get("params").unwrap(),
        &json!([
            signature.to_string(),
            {
                "encoding":"base64",
                "commitment":"confirmed",
                "maxSupportedTransactionVersion":0
            }
        ])
    );
}

#[tokio::test]
async fn unavailable_confirmed_transaction_or_metadata_is_none() {
    for result in [Value::Null, json!({"meta":null})] {
        let server = server(result_handler(result)).await;
        assert_eq!(
            client_with_response_cap(&server, 16_384)
                .confirmed_transaction(&Signature::from([8; 64]), Commitment::Confirmed)
                .await
                .unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn absent_confirmed_evidence_fields_stay_unavailable() {
    let ctx = common::Ctx::new();
    let transaction = common::assemble(&ctx, &[ctx.transfer(ctx.amount, ctx.decimals)], true);
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&transaction).unwrap());
    for meta in [
        json!({"err":null}),
        json!({"err":null,"innerInstructions":null,"preTokenBalances":null,"postTokenBalances":null}),
    ] {
        let server = server(result_handler(confirmed_result(&encoded, &meta))).await;
        let evidence = client_with_response_cap(&server, 16_384)
            .confirmed_transaction(&transaction.signatures[0], Commitment::Confirmed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(evidence.inner_instructions, None);
        assert_eq!(evidence.pre_token_balances, None);
        assert_eq!(evidence.post_token_balances, None);
        assert_eq!(
            evidence.account_keys,
            transaction.message.static_account_keys()
        );
    }
}

#[tokio::test]
async fn malformed_confirmed_transaction_shapes_are_faults() {
    let ctx = common::Ctx::new();
    let transaction = common::assemble(&ctx, &[ctx.transfer(ctx.amount, ctx.decimals)], true);
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&transaction).unwrap());
    let mut unsanitized = transaction.clone();
    let solana_message::VersionedMessage::V0(message) = &mut unsanitized.message else {
        panic!("fixture must be v0");
    };
    message
        .instructions
        .push(solana_message::compiled_instruction::CompiledInstruction {
            program_id_index: 200,
            accounts: Vec::new(),
            data: Vec::new(),
        });
    let unsanitized_encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&unsanitized).unwrap());
    for mut result in [
        json!({"meta":{}}),
        json!({"transaction":[null,"base64"],"meta":{}}),
        json!({"transaction":["not base64!","base64"],"meta":{}}),
        json!({"transaction":["AAAA","json"],"meta":{}}),
        confirmed_result(&unsanitized_encoded, &json!({})),
        confirmed_result(&encoded, &json!("bad")),
        confirmed_result(&encoded, &json!({"loadedAddresses":{"writable":"wrong"}})),
        confirmed_result(&encoded, &json!({"loadedAddresses":{"writable":[]}})),
        confirmed_result(
            &encoded,
            &json!({"loadedAddresses":{"writable":[ctx.mint.to_string()],"readonly":[]}}),
        ),
        confirmed_result(
            &encoded,
            &json!({"innerInstructions":[{"index":0,"instructions":[{"programIdIndex":255,"accounts":[],"data":""}]}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"innerInstructions":[{"index":99,"instructions":[]}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"preTokenBalances":[{"accountIndex":999,"mint":ctx.mint.to_string(),"uiTokenAmount":{"amount":"1"}}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"preTokenBalances":[{"accountIndex":0,"mint":ctx.mint.to_string(),"owner":7,"uiTokenAmount":{"amount":"1"}}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"preTokenBalances":[{"accountIndex":0,"mint":ctx.mint.to_string(),"programId":7,"uiTokenAmount":{"amount":"1"}}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"preTokenBalances":[{"accountIndex":0,"mint":ctx.mint.to_string(),"uiTokenAmount":{"amount":1}}]}),
        ),
        confirmed_result(
            &encoded,
            &json!({"postTokenBalances":[{"accountIndex":0,"mint":ctx.mint.to_string(),"uiTokenAmount":{"amount":"18446744073709551616"}}]}),
        ),
    ] {
        if let Some(meta) = result["meta"].as_object_mut() {
            meta.insert("err".into(), Value::Null);
        }
        let server = server(result_handler(result)).await;
        assert!(
            client_with_response_cap(&server, 16_384)
                .confirmed_transaction(&transaction.signatures[0], Commitment::Confirmed)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn send_transaction_matching_signature_is_accepted() {
    let signature = Signature::from([5; 64]);
    let server = server(result_handler(json!(signature.to_string()))).await;
    assert_eq!(
        client(&server)
            .send_transaction(b"tx", &signature)
            .await
            .unwrap(),
        r402_svm::provider::Sent::Accepted
    );
}

#[tokio::test]
async fn send_transaction_refusal_codes_are_refused_without_retry() {
    for code in [-32600, -32602, -32003, -32013] {
        let error_server = error_server(code).await;
        let signature = Signature::from([5; 64]);
        assert_eq!(
            client(&error_server)
                .send_transaction(b"tx", &signature)
                .await
                .unwrap(),
            r402_svm::provider::Sent::Refused
        );
        assert_eq!(requests(&error_server).len(), 2);
    }
}

async fn error_server(code: i64) -> Server {
    server(move |_, _| Reply::RpcError(code)).await
}

#[tokio::test]
async fn send_transaction_wrong_signature_error_minus_32005_and_http_500_are_faults() {
    let signature = Signature::from([5; 64]);
    let wrong = server(result_handler(json!(Signature::from([6; 64]).to_string()))).await;
    assert!(
        client(&wrong)
            .send_transaction(b"tx", &signature)
            .await
            .is_err()
    );

    let rpc_error = error_server(-32005).await;
    let fault = client(&rpc_error)
        .send_transaction(b"tx", &signature)
        .await
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Network);
    assert_eq!(requests(&rpc_error).len(), 2);

    let http_error = server(|_, _| Reply::Status(500)).await;
    assert!(
        client(&http_error)
            .send_transaction(b"tx", &signature)
            .await
            .is_err()
    );
}

fn client_endpoints(endpoints: Vec<RpcEndpoint>) -> RpcClient {
    RpcClient::new(
        &SOLANA_DEVNET.parse().unwrap(),
        endpoints,
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 2,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap()
}

fn endpoint(server: &Server) -> RpcEndpoint {
    RpcEndpoint::parse(&server.url).unwrap()
}

fn record_body(bodies: &Arc<Mutex<Vec<String>>>, request: &Value) {
    bodies.lock().unwrap().push(
        request
            .pointer("/params/0")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    );
}

#[tokio::test]
async fn uncertain_send_rebroadcasts_identical_bytes_until_accepted() {
    let signature = Signature::from([5; 64]);
    let first_bodies = Arc::new(Mutex::new(Vec::new()));
    let second_bodies = Arc::new(Mutex::new(Vec::new()));
    let first = server({
        let bodies = Arc::clone(&first_bodies);
        move |_, request| {
            record_body(&bodies, &request);
            Reply::Status(500)
        }
    })
    .await;
    let accepted = signature.to_string();
    let second = server({
        let bodies = Arc::clone(&second_bodies);
        move |_, request| {
            record_body(&bodies, &request);
            Reply::Json(json!(accepted))
        }
    })
    .await;
    let client = client_endpoints(vec![endpoint(&first), endpoint(&second)]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
    assert_eq!(
        first_bodies.lock().unwrap().as_slice(),
        second_bodies.lock().unwrap().as_slice()
    );
}

#[tokio::test]
async fn later_refusal_does_not_erase_earlier_uncertain_send() {
    let signature = Signature::from([5; 64]);
    let first = server(|_, _| Reply::Status(500)).await;
    let second = error_server(-32003).await;
    let client = client_endpoints(vec![endpoint(&first), endpoint(&second)]);
    assert!(client.send_transaction(b"tx", &signature).await.is_err());
}

#[tokio::test]
async fn first_definitive_refusal_is_terminal() {
    let signature = Signature::from([5; 64]);
    let first = error_server(-32003).await;
    let second = server(result_handler(json!(signature.to_string()))).await;
    let client = client_endpoints(vec![endpoint(&first), endpoint(&second)]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Refused
    );
    assert_eq!(requests(&second), Vec::<String>::new());
}

#[tokio::test]
async fn all_uncertain_sends_return_a_fault() {
    let signature = Signature::from([5; 64]);
    let first = server(|_, _| Reply::Status(500)).await;
    let second = server(|_, _| Reply::Status(503)).await;
    let client = client_endpoints(vec![endpoint(&first), endpoint(&second)]);
    assert!(client.send_transaction(b"tx", &signature).await.is_err());
    assert_eq!(requests(&first).len(), 2);
    assert_eq!(requests(&second).len(), 2);
}

#[tokio::test]
async fn connect_send_failure_still_fails_over() {
    let signature = Signature::from([5; 64]);
    let second = server(result_handler(json!(signature.to_string()))).await;
    let client = client_endpoints(vec![
        RpcEndpoint::parse("http://127.0.0.1:0").unwrap(),
        endpoint(&second),
    ]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
}

#[tokio::test]
async fn wrong_signature_is_uncertain_and_fails_over() {
    let signature = Signature::from([5; 64]);
    let first = server(result_handler(json!(Signature::from([6; 64]).to_string()))).await;
    let second = server(result_handler(json!(signature.to_string()))).await;
    let client = client_endpoints(vec![endpoint(&first), endpoint(&second)]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
}

#[tokio::test]
async fn read_retries_http_503_then_succeeds() {
    let server = server(|count, _| {
        if count <= 2 {
            Reply::Status(503)
        } else {
            Reply::Json(json!(55))
        }
    })
    .await;
    assert_eq!(
        client(&server)
            .block_height(Commitment::Finalized)
            .await
            .unwrap(),
        55
    );
    assert_eq!(requests(&server).len(), 4);
}

#[tokio::test]
async fn json_rpc_error_object_is_not_retried() {
    let server = error_server(-32005).await;
    assert!(
        client(&server)
            .block_height(Commitment::Finalized)
            .await
            .is_err()
    );
    assert_eq!(requests(&server).len(), 2);
}

#[tokio::test]
async fn timeout_is_timeout_fault_within_the_call_budget() {
    let server = server(|_, _| Reply::Hang).await;
    let start = Instant::now();
    let fault = client(&server)
        .block_height(Commitment::Finalized)
        .await
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Timeout);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn chunked_body_cap_fails_without_content_length() {
    let server = server(|_, _| Reply::Chunked).await;
    let fault = client(&server)
        .block_height(Commitment::Finalized)
        .await
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Network);
}

async fn backoff_durations(entropy: Arc<dyn Entropy>) -> Vec<Duration> {
    let server = server(|_, _| Reply::Status(500)).await;
    let sleeper = Arc::new(RecordingSleeper::default());
    let client = RpcClient::new(
        &SOLANA_DEVNET.parse().unwrap(),
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 2,
            max_response_bytes: 1_024,
            sleeper: Arc::<RecordingSleeper>::clone(&sleeper),
            entropy,
        },
    )
    .unwrap();
    assert!(client.block_height(Commitment::Finalized).await.is_err());
    sleeper.durations()
}

#[tokio::test]
async fn fixed_entropy_sets_the_exact_backoff_durations() {
    let durations = backoff_durations(Arc::new(FixedEntropy([0, 0, 0, 123]))).await;
    assert_eq!(
        durations,
        vec![Duration::from_millis(173), Duration::from_millis(346),]
    );
}

#[tokio::test]
async fn failing_entropy_uses_zero_as_the_backoff_randomness() {
    let durations = backoff_durations(Arc::new(FailingEntropy)).await;
    assert_eq!(
        durations,
        vec![Duration::from_millis(50), Duration::from_millis(100)]
    );
}

fn assert_no_secret(secret: &str, fault: &Fault, client: &RpcClient) {
    let fault_display = format!("{fault}");
    let fault_debug = format!("{fault:?}");
    let client_debug = format!("{client:?}");
    assert!(!fault_display.contains(secret), "{fault_display}");
    assert!(!fault_debug.contains(secret), "{fault_debug}");
    assert!(!client_debug.contains(secret), "{client_debug}");
    let mut source = std::error::Error::source(fault);
    while let Some(error) = source {
        assert!(!error.to_string().contains(secret));
        assert!(!format!("{error:?}").contains(secret));
        source = error.source();
    }
}

#[tokio::test]
async fn endpoint_secret_is_redacted_from_faults_sources_and_debug() {
    let server = server(|_, _| Reply::Status(500)).await;
    let secret_url = format!("{}/secret-path-token", server.url);
    let client = RpcClient::new(
        &SOLANA_DEVNET.parse().unwrap(),
        vec![RpcEndpoint::parse(&secret_url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(100),
            read_retries: 0,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap();
    let fault = client
        .block_height(Commitment::Finalized)
        .await
        .unwrap_err();
    assert_no_secret("secret-path-token", &fault, &client);
}

/// Regression: simulation runs at the processed commitment. A blockhash
/// the client fetched at the processed commitment can be unknown to the
/// confirmed bank its height lags behind, so simulation at confirmed
/// intermittently rejected fresh payments as `BlockhashNotFound`.
#[tokio::test]
async fn simulate_uses_the_processed_commitment() {
    let server = server(|_, request| {
        if request.get("method").and_then(Value::as_str) == Some("simulateTransaction") {
            let config = &request["params"][1];
            assert_eq!(config["commitment"], json!("processed"));
        }
        Reply::Json(json!({"value":{"unitsConsumed":1,"err":null}}))
    })
    .await;
    let error = client(&server)
        .simulate(b"tx", false, false)
        .await
        .unwrap()
        .error;
    assert_eq!(error, None);
}

#[test]
fn endpoint_parse_refuses_non_http_and_missing_host() {
    assert!(RpcEndpoint::parse("not-a-url").is_err());
    assert!(RpcEndpoint::parse("ftp://example.com").is_err());
    assert!(RpcEndpoint::parse("http://example.com").is_ok());
    assert!(RpcEndpoint::parse("https://example.com:443/x").is_ok());
}

#[test]
fn client_rejects_empty_endpoints_foreign_namespace_and_bad_reference() {
    let network: r402_core::network::Network = SOLANA_DEVNET.parse().unwrap();
    assert!(RpcClient::new(&network, vec![], transport(), default_config()).is_err());
    let endpoint = RpcEndpoint::parse("http://127.0.0.1:1").unwrap();
    let evm: r402_core::network::Network = "eip155:1".parse().unwrap();
    assert!(RpcClient::new(&evm, vec![endpoint.clone()], transport(), default_config()).is_err());
    let short: r402_core::network::Network = "solana:abc".parse().unwrap();
    assert!(RpcClient::new(&short, vec![endpoint], transport(), default_config()).is_err());
}

#[tokio::test]
async fn identity_is_requested_once_per_endpoint() {
    let server = server(result_handler(json!(55))).await;
    let client = client(&server);
    client.block_height(Commitment::Finalized).await.unwrap();
    client.block_height(Commitment::Finalized).await.unwrap();
    client.block_height(Commitment::Finalized).await.unwrap();
    let methods = requests(&server);
    assert_eq!(methods.iter().filter(|m| *m == "getGenesisHash").count(), 1);
}

#[tokio::test]
async fn an_endpoint_on_the_wrong_chain_is_fenced_for_reads() {
    // The stub answers the devnet genesis; a client configured for a
    // different chain fences the endpoint and fails closed.
    let server = server(result_handler(json!(55))).await;
    let mismatched_network: r402_core::network::Network =
        "solana:AtWTRABZaYq6iMfeYKouRu166VU2xqa1".parse().unwrap();
    let client = RpcClient::new(
        &mismatched_network,
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 2,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap();
    let fault = client
        .block_height(Commitment::Finalized)
        .await
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::ChainIdentity);
    let methods = requests(&server);
    assert!(
        methods.iter().all(|m| m == "getGenesisHash"),
        "only identity requests may reach a mismatched endpoint: {methods:?}"
    );
}

#[tokio::test]
async fn a_send_to_a_mismatched_chain_is_refused_without_transmission() {
    let server = server(result_handler(json!(Signature::from([5; 64]).to_string()))).await;
    let signature = Signature::from([5; 64]);
    // Build a client whose network does not match the central genesis answer.
    let mismatched_network: r402_core::network::Network =
        "solana:AtWTRABZaYq6iMfeYKouRu166VU2xqa1".parse().unwrap();
    let client = RpcClient::new(
        &mismatched_network,
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 0,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap();
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Refused
    );
    let methods = requests(&server);
    assert!(
        methods.iter().all(|m| m == "getGenesisHash"),
        "a mismatched endpoint must never transmit: {methods:?}"
    );
}

fn failover_client(endpoints: Vec<RpcEndpoint>) -> RpcClient {
    RpcClient::new(
        &SOLANA_DEVNET.parse().unwrap(),
        endpoints,
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 3,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn reads_and_sends_fail_over_a_refused_port() {
    let good = server(result_handler(json!(55))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&common::closed_url()).unwrap(),
        RpcEndpoint::parse(&good.url).unwrap(),
    ]);
    assert_eq!(
        client.block_height(Commitment::Finalized).await.unwrap(),
        55
    );
    let signature = Signature::from([5; 64]);
    let sending = server(result_handler(json!(Signature::from([5; 64]).to_string()))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&common::closed_url()).unwrap(),
        RpcEndpoint::parse(&sending.url).unwrap(),
    ]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
    assert!(
        requests(&sending).contains(&"sendTransaction".to_owned()),
        "the good endpoint saw the transaction"
    );
}

#[tokio::test]
async fn an_http_500_send_rebroadcasts_to_the_next_endpoint() {
    let failing = server(|_, _| Reply::Status(500)).await;
    let good = server(result_handler(json!(Signature::from([5; 64]).to_string()))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&failing.url).unwrap(),
        RpcEndpoint::parse(&good.url).unwrap(),
    ]);
    let signature = Signature::from([5; 64]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted,
        "an uncertain send is rebroadcast with identical bytes"
    );
    assert!(
        requests(&good).contains(&"sendTransaction".to_owned()),
        "the next endpoint saw the transaction: {:?}",
        requests(&good)
    );
}

#[tokio::test]
async fn a_timed_out_send_rebroadcasts_to_the_next_endpoint() {
    let hanging = server(|_, request| {
        if request.get("method").and_then(Value::as_str) == Some("sendTransaction") {
            Reply::Hang
        } else {
            Reply::Json(json!(55))
        }
    })
    .await;
    let signature = Signature::from([5; 64]);
    let good = server(result_handler(json!(signature.to_string()))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&hanging.url).unwrap(),
        RpcEndpoint::parse(&good.url).unwrap(),
    ]);
    let start = Instant::now();
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(
        requests(&good).contains(&"sendTransaction".to_owned()),
        "an unknown-outcome transaction is rebroadcast with identical bytes"
    );
}

#[tokio::test]
async fn a_wrong_chain_endpoint_only_sees_identity_requests() {
    let wrong_genesis = "4uVABZaYq6iMfeYKouRu166VU2xqa1Wca4atbr57Xm1";
    let wrong = server_impl(wrong_genesis.to_owned(), result_handler(json!(55))).await;
    let good = server(result_handler(json!(55))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&wrong.url).unwrap(),
        RpcEndpoint::parse(&good.url).unwrap(),
    ]);
    assert_eq!(
        client.block_height(Commitment::Finalized).await.unwrap(),
        55
    );
    let signature = Signature::from([5; 64]);
    let sending = server_impl(
        wrong_genesis.to_owned(),
        result_handler(json!(Signature::from([5; 64]).to_string())),
    )
    .await;
    let accepted = server(result_handler(json!(Signature::from([5; 64]).to_string()))).await;
    let client = failover_client(vec![
        RpcEndpoint::parse(&sending.url).unwrap(),
        RpcEndpoint::parse(&accepted.url).unwrap(),
    ]);
    assert_eq!(
        client.send_transaction(b"tx", &signature).await.unwrap(),
        r402_svm::provider::Sent::Accepted
    );
    for wrong_server in [&wrong, &sending] {
        let methods = requests(wrong_server);
        assert!(
            methods.iter().all(|m| m == "getGenesisHash"),
            "wrong-chain endpoint saw only identity requests: {methods:?}"
        );
    }
}

#[tokio::test]
async fn genesis_hash_and_balance_parse() {
    let hash = Hash::new_from_array([9; 32]);
    let text = hash.to_string();
    let network: r402_core::network::Network = format!("solana:{}", &text[..32]).parse().unwrap();
    let server = server_impl(text, |_, request| {
        if request.get("method").and_then(Value::as_str) == Some("getBalance") {
            Reply::Json(json!({"value": 42}))
        } else {
            Reply::Json(json!(55))
        }
    })
    .await;
    let client = RpcClient::new(
        &network,
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 1,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap();
    assert_eq!(client.genesis_hash().await.unwrap(), hash);
    assert_eq!(
        client
            .balance(&solana_address::Address::new_from_array([3; 32]))
            .await
            .unwrap(),
        42
    );
}

/// Child side of the proxy regression test: builds a client for a local
/// stub while every proxy variable points at a black hole. With proxies
/// disabled on the client the loopback requests still reach the stub.
#[tokio::test]
async fn proxy_child_worker() {
    if std::env::var("R402_PROXY_CHILD").is_err() {
        return;
    }
    let hash = Hash::new_from_array([9; 32]);
    let text = hash.to_string();
    let network: r402_core::network::Network = format!("solana:{}", &text[..32]).parse().unwrap();
    let blockhash = Hash::new_from_array([4; 32]);
    let blockhash_text = blockhash.to_string();
    let server = server_impl(text, move |_, request| {
        if request.get("method").and_then(Value::as_str) == Some("getLatestBlockhash") {
            Reply::Json(json!({"value":{"blockhash":blockhash_text,"lastValidBlockHeight":44}}))
        } else {
            Reply::Json(json!(55))
        }
    })
    .await;
    let client = RpcClient::new(
        &network,
        vec![RpcEndpoint::parse(&server.url).unwrap()],
        transport(),
        RpcConfig {
            timeout: Duration::from_millis(500),
            read_retries: 1,
            max_response_bytes: 1_024,
            sleeper: Arc::new(TokioSleeper),
            entropy: Arc::new(r402_core::entropy::OsEntropy),
        },
    )
    .unwrap();
    assert_eq!(client.genesis_hash().await.unwrap(), hash);
    let latest = client.latest_blockhash().await.unwrap();
    assert_eq!(latest.blockhash, blockhash);
    let before = requests(&server).len();
    println!("stub_requests={before}");
    // control: a default reqwest client honours the proxy variables, so its
    // request to the stub never arrives — it goes to the black hole instead
    let control = reqwest::Client::builder().build().unwrap();
    let outcome = control
        .post(&server.url)
        .timeout(Duration::from_millis(500))
        .body("{}")
        .send()
        .await;
    assert!(outcome.is_err(), "control must fail through the black hole");
    assert_eq!(
        requests(&server).len(),
        before,
        "the control request never reached the stub"
    );
}

/// Regression for the macOS system-proxy failure: reqwest's default
/// system-proxy feature routes even loopback traffic through the proxy
/// and ignores the exception list, so a plaintext request to 127.0.0.1
/// never reached the node. The client must bypass every proxy.
#[tokio::test]
async fn loopback_requests_bypass_configured_proxies() {
    // the accept loop must not share the test's runtime: the child wait
    // below blocks it, so a plain thread owns the black-hole listener
    let black_hole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = black_hole.local_addr().unwrap().port();
    let accepted = Arc::new(Mutex::new(0_usize));
    let counting = Arc::clone(&accepted);
    let sink = std::thread::spawn(move || {
        loop {
            if let Ok((socket, _)) = black_hole.accept() {
                *counting.lock().unwrap() += 1;
                drop(socket);
            }
        }
    });
    drop(sink);
    let proxy = format!("http://127.0.0.1:{port}");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "proxy_child_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("R402_PROXY_CHILD", "1")
        .env("HTTP_PROXY", &proxy)
        .env("http_proxy", &proxy)
        .env("HTTPS_PROXY", &proxy)
        .env("ALL_PROXY", &proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        stdout.contains("1 passed"),
        "the worker test must run in the child: {stdout}"
    );
    assert!(
        stdout.contains("stub_requests="),
        "the child must report stub requests: {stdout}"
    );
    assert!(
        *accepted.lock().unwrap() >= 1,
        "the control client must have reached the black-hole proxy"
    );
}

#[tokio::test]
async fn confirmed_identity_and_explicit_execution_success_are_required() {
    let ctx = common::Ctx::new();
    let mut tx = common::assemble(&ctx, &[ctx.transfer(ctx.amount, ctx.decimals)], true);
    let signature = tx.signatures[0];
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    tx.message
        .set_recent_blockhash(Hash::new_from_array([93; 32]));
    let altered =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    for (sig, wire, meta) in [
        (Signature::from([35; 64]), &encoded, json!({"err":null})),
        (signature, &encoded, json!({})),
        (signature, &encoded, json!({"err":"BlockhashNotFound"})),
        (signature, &altered, json!({"err":null})),
    ] {
        let server = server(result_handler(confirmed_result(wire, &meta))).await;
        assert!(
            client_with_response_cap(&server, 16_384)
                .confirmed_transaction(&sig, Commitment::Confirmed)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn malformed_status_or_duplicate_processing_cannot_prove_failed_execution() {
    for err in [
        json!(false),
        json!({}),
        json!("AlreadyProcessed"),
        json!("BlockhashNotFound"),
        json!({"InstructionError":[]}),
    ] {
        let server = server(result_handler(
            json!({"value":[{"slot":7,"confirmationStatus":"finalized","err":err}]}),
        ))
        .await;
        assert!(
            client(&server)
                .signature_status(&Signature::default())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn successful_simulation_requires_explicit_units_and_error_fields() {
    for value in [
        json!({"err":null}),
        json!({"unitsConsumed":1}),
        json!({"unitsConsumed":1.5,"err":null}),
    ] {
        let server = server(result_handler(json!({"value":value}))).await;
        assert!(client(&server).simulate(b"tx", false, true).await.is_err());
    }
}
