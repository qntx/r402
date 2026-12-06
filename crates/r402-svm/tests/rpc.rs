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

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use r402_core::error::{Fault, FaultKind};
use r402_svm::provider::{ChainError, Commitment, Provider};
use r402_svm::rpc::{RpcClient, RpcConfig};
use serde_json::{Value, json};
use solana_hash::Hash;
use solana_signature::Signature;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
                let count = {
                    let mut requests = seen.lock().unwrap();
                    requests.push(
                        json.get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    );
                    requests.len()
                };
                match handler(count, json) {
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
    RpcClient::new(
        &server.url,
        RpcConfig {
            timeout: Duration::from_millis(150),
            read_retries: 2,
            max_response_bytes: 1_024,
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
            "simulateTransaction" => Reply::Json(json!({"value":{"err":{"InstructionError":[2,{"Custom":1}]}}})),
            "getSignatureStatuses" => Reply::Json(json!({"value":[{"confirmationStatus":"finalized","err":null}]})),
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
        client.simulate(b"tx", false).await.unwrap().error,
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
            "getAccountInfo",
            "getLatestBlockhash",
            "getBlockHeight",
            "simulateTransaction",
            "getSignatureStatuses"
        ]
    );
}

async fn simulation_error(err: Value) -> ChainError {
    let server = server(result_handler(json!({"value":{"err":err}}))).await;
    client(&server)
        .simulate(b"tx", false)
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
        assert_eq!(requests(&error_server).len(), 1);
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
    assert_eq!(requests(&rpc_error).len(), 1);

    let http_error = server(|_, _| Reply::Status(500)).await;
    assert!(
        client(&http_error)
            .send_transaction(b"tx", &signature)
            .await
            .is_err()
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
    assert_eq!(requests(&server).len(), 3);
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
    assert_eq!(requests(&server).len(), 1);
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
    assert_eq!(requests(&server).len(), 1);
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
        &secret_url,
        RpcConfig {
            timeout: Duration::from_millis(100),
            read_retries: 0,
            max_response_bytes: 1_024,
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
        Reply::Json(json!({"value":{"err":null}}))
    })
    .await;
    let error = client(&server).simulate(b"tx", false).await.unwrap().error;
    assert_eq!(error, None);
}
