//! Live cross-implementation tests with the TypeScript x402 SVM reference.

#![cfg(all(
    feature = "rpc",
    feature = "keypair",
    feature = "client",
    feature = "server",
    feature = "facilitator"
))]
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
    clippy::print_stdout,
    reason = "test assertions and interop output"
)]

#[path = "common/chain.rs"]
mod chain;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chain::{
    SystemClock, TestRpc, TokioSleeper, Validator, rpc_url, setup_token, validator_network,
};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, FacilitatorMechanism, PayloadContext, ServerMechanism, VerifyContext,
};
use r402_core::settle::{self, Backoff};
use r402_core::settlement::{ClaimantKey, SettlementLedger};
use r402_core::time::Clock;
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements, SupportedKind};
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::programs::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use r402_svm::provider::{Provider, Submitter};
use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
use r402_svm::server::ExactSvmServer;
use r402_svm::signer::{LocalSigner, Signer};
use r402_transport::{Endpoint as RpcEndpoint, ReqwestTransport};
use serde_json::{Map, Value, json};
use solana_address::Address;
use solana_keypair::{Keypair, Signer as _};

fn rpc_config() -> RpcConfig {
    RpcConfig {
        timeout: Duration::from_secs(10),
        read_retries: 2,
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(TokioSleeper),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

fn local_signer(keypair: &Keypair) -> Arc<dyn Signer> {
    let mut bytes = keypair.insecure_clone().to_bytes();
    Arc::new(LocalSigner::from_keypair_bytes(&mut bytes).unwrap())
}

struct Actors {
    network: r402_core::network::Network,
    buyer: Keypair,
    merchant: Keypair,
    fee: Keypair,
    client: ExactSvmClient,
    mechanism: Arc<dyn FacilitatorMechanism>,
    clock: Arc<SystemClock>,
}

async fn actors() -> Actors {
    let buyer = Keypair::new();
    let merchant = Keypair::new();
    let fee = Keypair::new();
    let test_rpc = TestRpc::new(rpc_url());
    test_rpc.airdrop(&buyer.pubkey(), 2_000_000_000).await;
    test_rpc.airdrop(&fee.pubkey(), 2_000_000_000).await;

    let network = validator_network(&test_rpc).await;
    let rpc = Arc::new(
        RpcClient::new(
            &network,
            vec![RpcEndpoint::parse(rpc_url()).unwrap()],
            Arc::new(ReqwestTransport::new().unwrap()),
            rpc_config(),
        )
        .unwrap(),
    );
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(&rpc),
        vec![local_signer(&fee)],
    ));
    let clock = Arc::new(SystemClock);
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&clock);
    let mechanism = Arc::new(
        ExactSvmFacilitator::new(
            network.clone(),
            provider,
            submitter,
            clock_trait,
            FacilitatorConfig::default(),
        )
        .unwrap(),
    );
    let client_provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let client = ExactSvmClient::new(
        local_signer(&buyer),
        client_provider,
        Arc::new(r402_core::entropy::OsEntropy),
        ClientConfig::default(),
    )
    .unwrap();
    Actors {
        network,
        buyer,
        merchant,
        fee,
        client,
        mechanism,
        clock,
    }
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn typescript_requirements(requirements: &PaymentRequirements) -> Value {
    let mut value = serde_json::to_value(requirements).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .insert("network".to_owned(), json!(SOLANA_DEVNET));
    value
}

fn typescript_payment_payload(payload: &PaymentPayload) -> Value {
    let mut value = serde_json::to_value(payload).unwrap();
    value
        .get_mut("accepted")
        .and_then(Value::as_object_mut)
        .unwrap()
        .insert("network".to_owned(), json!(SOLANA_DEVNET));
    value
}

fn requirements(
    actors: &Actors,
    mint: Address,
    amount: u64,
    extra: Option<Map<String, Value>>,
) -> PaymentRequirements {
    let network = actors.network.clone();
    let draft = PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network,
        amount: amount.into(),
        asset: mint.to_string(),
        pay_to: actors.merchant.pubkey().to_string(),
        max_timeout_seconds: 60,
        extra,
    };
    let server = ExactSvmServer::new().unwrap();
    let kind = SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme.clone(),
        network: draft.network.clone(),
        extra: actors.mechanism.kind_extra(&draft.network),
    };
    server.finish_requirements(draft, &kind).unwrap()
}

fn ts_request(requirements: &PaymentRequirements, partial: &Value) -> PaymentRequest {
    assert_eq!(partial.get("x402Version"), Some(&json!(2)));
    let expected = typescript_requirements(requirements);
    let mut accepted = partial
        .get("accepted")
        .cloned()
        .unwrap_or_else(|| expected.clone());
    assert_eq!(&accepted, &expected);
    accepted.as_object_mut().unwrap().insert(
        "network".to_owned(),
        json!(requirements.network.to_string()),
    );
    let accepted = serde_json::from_value(accepted).unwrap();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted,
            payload: object(partial.get("payload").unwrap()),
            extensions: None,
        },
        payment_requirements: requirements.clone(),
    }
}

async fn rust_request(actors: &Actors, requirements: &PaymentRequirements) -> PaymentRequest {
    let payload = actors
        .client
        .create_payload(
            requirements,
            &PayloadContext {
                now: actors.clock.now(),
                extensions: None,
            },
        )
        .await
        .unwrap();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: requirements.clone(),
            payload: payload.payload,
            extensions: None,
        },
        payment_requirements: requirements.clone(),
    }
}

fn run_node(workspace: &Path, input: &Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ts/interop.mjs");
    let mut child = Command::new("node")
        .arg(script)
        .current_dir(workspace)
        .env("R402_TS_INTEROP_DIR", workspace)
        .env("NODE_PATH", workspace.join("node_modules"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start node interop harness");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(serde_json::to_string(input).unwrap().as_bytes())
        .expect("write node interop input");
    let output = child.wait_with_output().expect("wait for node interop");
    assert!(
        output.status.success(),
        "node interop failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse node interop output")
}

fn keypair_bytes(keypair: &Keypair) -> Vec<u8> {
    keypair.insecure_clone().to_bytes().to_vec()
}

fn vectors_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/ts-client.json")
}

fn generation_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[allow(
    clippy::too_many_lines,
    reason = "the interop scenario records setup, both verification directions, settlement, and vectors in one ledger session"
)]
#[tokio::test(flavor = "multi_thread")]
async fn typescript_exact_svm_interop() {
    let Some(workspace) = std::env::var_os("R402_TS_INTEROP_DIR").map(PathBuf::from) else {
        println!("skipped: R402_TS_INTEROP_DIR is not set to the x402 TypeScript workspace");
        return;
    };
    assert!(
        workspace
            .join("packages/mechanisms/svm/package.json")
            .is_file(),
        "R402_TS_INTEROP_DIR does not contain packages/mechanisms/svm/package.json: {}",
        workspace.display()
    );
    let Some(mut validator) = Validator::start() else {
        panic!(
            "solana-test-validator not found while R402_TS_INTEROP_DIR is set; set R402_SOLANA_TEST_VALIDATOR to the pinned Agave v4.4.2 binary"
        );
    };
    let rpc = TestRpc::new(rpc_url());
    validator.wait_ready(&rpc).await;

    let actors = actors().await;
    let spl = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        1_000_000,
    )
    .await;
    let token_2022 = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_2022_PROGRAM,
        1_000_000,
    )
    .await;
    let memo_extra = object(&json!({"memo":"ts-interop-required-memo"}));
    let cases = [
        (
            "spl-plain",
            spl.clone(),
            requirements(&actors, spl.mint, 41_000, None),
        ),
        (
            "token-2022-plain",
            token_2022.clone(),
            requirements(&actors, token_2022.mint, 42_000, None),
        ),
        (
            "spl-memo",
            spl.clone(),
            requirements(&actors, spl.mint, 43_000, Some(memo_extra)),
        ),
    ];
    let requirements_json: Vec<Value> = cases
        .iter()
        .map(|(_, _, requirements)| typescript_requirements(requirements))
        .collect();
    let ts_client = run_node(
        &workspace,
        &json!({
            "mode":"client",
            "rpcUrl":rpc_url(),
            "buyerKeypair":keypair_bytes(&actors.buyer),
            "requirements":requirements_json,
        }),
    );
    let partials = ts_client
        .get("payloads")
        .and_then(Value::as_array)
        .expect("TS client payloads");
    assert_eq!(partials.len(), cases.len());

    let mut vector_cases = Vec::new();
    let mut rust_verify_cases = Vec::new();
    for ((name, token, finished), partial) in cases.iter().zip(partials.iter()) {
        let request = ts_request(finished, partial);
        let verified = actors
            .mechanism
            .verify(
                &request,
                &VerifyContext {
                    now: actors.clock.now(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified.payer, Some(actors.buyer.pubkey().to_string()));
        println!("ts-client {name}: rust verify ok");

        if *name == "spl-plain" {
            let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
            let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
            let ledger_trait: Arc<dyn SettlementLedger> = ledger;
            let claimant = ClaimantKey::new("svm-ts-interop").unwrap();
            let settled = settle::settle(
                &request,
                Some(&claimant),
                actors.mechanism.settlement(),
                ledger_trait.as_ref(),
                actors.clock.as_ref(),
                &TokioSleeper,
                actors.clock.now().saturating_add(Duration::from_secs(30)),
                Backoff {
                    initial: Duration::from_millis(250),
                    max: Duration::from_secs(1),
                },
            )
            .await
            .unwrap();
            assert!(settled.success, "{settled:?}");
            println!(
                "ts-client {name}: rust settle ok transaction={}",
                settled.transaction
            );
        }

        let rust = rust_request(&actors, finished).await;
        rust_verify_cases.push(json!({
            "payload":typescript_payment_payload(&rust.payment_payload),
            "requirements":typescript_requirements(finished),
        }));
        vector_cases.push(json!({
            "name":name,
            "requirements":typescript_requirements(finished),
            "payload":partial.get("payload").unwrap().clone(),
            "buyer":actors.buyer.pubkey().to_string(),
            "feePayer":actors.fee.pubkey().to_string(),
            "mint":{
                "address":token.mint.to_string(),
                "program":token.program.to_string(),
                "decimals":6,
            },
        }));
    }

    let ts_verify = run_node(
        &workspace,
        &json!({
            "mode":"verify",
            "rpcUrl":rpc_url(),
            "feePayerKeypair":keypair_bytes(&actors.fee),
            "cases":rust_verify_cases,
        }),
    );
    let results = ts_verify
        .get("results")
        .and_then(Value::as_array)
        .expect("TS verify results")
        .clone();
    assert_eq!(results.len(), cases.len());
    for ((name, _, _), (case, result)) in cases
        .iter()
        .zip(vector_cases.iter_mut().zip(results.iter()))
    {
        assert_eq!(
            result.get("isValid").and_then(Value::as_bool),
            Some(true),
            "TS verify rejected Rust payload for {name}: {result}"
        );
        println!(
            "rust-client {name}: ts verify {}",
            serde_json::to_string(result).unwrap()
        );
        case["tsVerificationOfRustPayload"] = result.clone();
    }

    if std::env::var("R402_TS_INTEROP_RECORD").as_deref() == Ok("1") {
        let vectors = json!({
            "metadata":{
                "x402Commit":"6db240ae6b70fd8b5bc9eb02b9224c53a9d664da",
                "node":"26.14.0",
                "pnpm":"11.1.1",
                "@x402/svm":"2.34.0",
                "@solana/kit":"8.4.0",
                "generatedAt":generation_unix(),
                "note":"@x402/svm accepts only mainnet/devnet/testnet; the live harness labels requirements as devnet for the TypeScript side and executes against a local solana-test-validator; Solana transactions carry no chain id; r402 verified every payload and settled the spl-plain payload under the validator's genesis network."
            },
            "cases":vector_cases,
        });
        let path = vectors_path();
        std::fs::create_dir_all(path.parent().unwrap())
            .expect("create TypeScript vector directory");
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&vectors).unwrap()),
        )
        .expect("write TypeScript client vectors");
        println!("recorded TypeScript vectors");
    }
}
