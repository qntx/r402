//! Node-hosted behaviour tests for the fetch transport under both RPC stacks.

#![cfg(target_arch = "wasm32")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_assert_message,
    clippy::future_not_send,
    clippy::indexing_slicing,
    reason = "wasm behaviour tests use concise panic-driven fixtures"
)]

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::Bytes;
use js_sys::Promise;
use r402_core::error::FaultKind;
use r402_core::network::Network;
use r402_evm::provider::{Provider as EvmProvider, SendOutcome, SendRejection};
use r402_evm::rpc::{RpcConfig as EvmRpcConfig, RpcProvider};
use r402_svm::provider::{Provider as SvmProvider, Sent};
use r402_svm::rpc::{RpcClient, RpcConfig as SvmRpcConfig};
use r402_transport::Endpoint;
use r402_wasm_example::{FetchTransport, TimeoutSleeper};
use serde_json::Value;
use solana_signature::Signature;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen(module = "/tests/stub.js")]
extern "C" {
    #[wasm_bindgen(js_name = startServer)]
    fn start_server(config: &str) -> Promise;
    #[wasm_bindgen(js_name = stopServer)]
    fn stop_server(port: u16) -> Promise;
    #[wasm_bindgen(js_name = methods)]
    fn methods_json(port: u16) -> String;
}

async fn start(config: &str) -> u16 {
    let value = JsFuture::from(start_server(config))
        .await
        .expect("server start");
    value
        .as_string()
        .expect("port string")
        .parse()
        .expect("port")
}

async fn stop(port: u16) {
    drop(JsFuture::from(stop_server(port)).await);
}

fn methods(port: u16) -> Vec<String> {
    serde_json::from_str::<Value>(&methods_json(port))
        .expect("methods json")
        .as_array()
        .expect("methods array")
        .iter()
        .filter_map(|method| method.as_str().map(str::to_owned))
        .collect()
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint::parse(&format!("http://127.0.0.1:{port}/hidden?key=secret")).expect("endpoint")
}

fn refused_endpoint() -> Endpoint {
    Endpoint::parse("http://127.0.0.1:1").expect("endpoint")
}

fn evm_network() -> Network {
    "eip155:1".parse().expect("network")
}

fn svm_network() -> Network {
    r402_svm::networks::SOLANA_DEVNET.parse().expect("network")
}

fn evm_config(timeout: Duration, retries: usize) -> EvmRpcConfig {
    EvmRpcConfig {
        timeout,
        retries,
        backoff_initial: Duration::from_millis(1),
        backoff_max: Duration::from_millis(2),
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(TimeoutSleeper),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

fn svm_config(timeout: Duration, retries: u8) -> SvmRpcConfig {
    SvmRpcConfig {
        timeout,
        read_retries: retries,
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(TimeoutSleeper),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

fn evm_provider(endpoints: Vec<Endpoint>, timeout: Duration, retries: usize) -> RpcProvider {
    RpcProvider::new(
        &evm_network(),
        endpoints,
        Arc::new(FetchTransport),
        evm_config(timeout, retries),
    )
    .expect("evm provider")
}

fn svm_client(endpoints: Vec<Endpoint>, timeout: Duration, retries: u8) -> RpcClient {
    RpcClient::new(
        &svm_network(),
        endpoints,
        Arc::new(FetchTransport),
        svm_config(timeout, retries),
    )
    .expect("svm client")
}

#[wasm_bindgen_test]
async fn evm_read_over_fetch() {
    let port = start(r#"{"mechanism":"evm"}"#).await;
    let provider = evm_provider(vec![endpoint(port)], Duration::from_secs(2), 0);
    assert_eq!(provider.block_number().await.expect("block number"), 42);
    assert_eq!(methods(port), ["eth_chainId", "eth_blockNumber"]);
    stop(port).await;
}

#[wasm_bindgen_test]
async fn evm_read_retries_once_then_succeeds() {
    let port = start(r#"{"mechanism":"evm","failures":1}"#).await;
    let provider = evm_provider(vec![endpoint(port)], Duration::from_secs(2), 1);
    assert_eq!(provider.block_number().await.expect("block number"), 42);
    assert_eq!(
        methods(port),
        ["eth_chainId", "eth_blockNumber", "eth_blockNumber"]
    );
    stop(port).await;
}

#[wasm_bindgen_test]
async fn evm_read_and_send_fail_over_from_a_refused_endpoint() {
    let port = start(r#"{"mechanism":"evm"}"#).await;
    let provider = evm_provider(
        vec![refused_endpoint(), endpoint(port)],
        Duration::from_secs(2),
        1,
    );
    assert_eq!(provider.block_number().await.expect("block number"), 42);
    let raw = Bytes::from_static(&[0xaa]);
    assert_eq!(
        provider.send_raw(&raw).await.expect("send"),
        SendOutcome::Accepted
    );
    let seen = methods(port);
    assert!(seen.contains(&"eth_blockNumber".to_owned()));
    assert!(seen.contains(&"eth_sendRawTransaction".to_owned()));
    stop(port).await;
}

#[wasm_bindgen_test]
async fn evm_identity_mismatch_quarantines_the_endpoint() {
    let port = start(r#"{"mechanism":"evm","chainId":"0x2"}"#).await;
    let provider = evm_provider(vec![endpoint(port)], Duration::from_secs(2), 0);
    let fault = provider.block_number().await.expect_err("wrong chain");
    assert_eq!(fault.kind(), FaultKind::ChainIdentity);
    let raw = Bytes::from_static(&[0xaa]);
    assert_eq!(
        provider.send_raw(&raw).await.expect("send outcome"),
        SendOutcome::Rejected(SendRejection::Unreachable)
    );
    assert_eq!(methods(port), ["eth_chainId"]);
    stop(port).await;
}

#[wasm_bindgen_test]
async fn evm_timeout_is_a_timeout_fault() {
    let port = start(r#"{"mechanism":"evm","delayMs":300}"#).await;
    let provider = evm_provider(vec![endpoint(port)], Duration::from_millis(50), 0);
    let fault = provider.block_number().await.expect_err("timeout");
    assert_eq!(fault.kind(), FaultKind::Timeout);
    stop(port).await;
}

#[wasm_bindgen_test]
async fn svm_read_over_fetch() {
    let port = start(r#"{"mechanism":"svm"}"#).await;
    let client = svm_client(vec![endpoint(port)], Duration::from_secs(2), 0);
    assert_eq!(
        client
            .block_height(r402_svm::provider::Commitment::Finalized)
            .await
            .expect("block height"),
        55
    );
    assert_eq!(methods(port), ["getGenesisHash", "getBlockHeight"]);
    stop(port).await;
}

#[wasm_bindgen_test]
async fn svm_read_retries_once_then_succeeds() {
    let port = start(r#"{"mechanism":"svm","failures":1}"#).await;
    let client = svm_client(vec![endpoint(port)], Duration::from_secs(2), 1);
    assert_eq!(
        client
            .block_height(r402_svm::provider::Commitment::Finalized)
            .await
            .expect("block height"),
        55
    );
    assert_eq!(
        methods(port),
        ["getGenesisHash", "getBlockHeight", "getBlockHeight"]
    );
    stop(port).await;
}

#[wasm_bindgen_test]
async fn svm_read_and_send_fail_over_from_a_refused_endpoint() {
    let signature = Signature::from([7; 64]);
    let config = format!(r#"{{"mechanism":"svm","signature":"{signature}"}}"#);
    let port = start(&config).await;
    let client = svm_client(
        vec![refused_endpoint(), endpoint(port)],
        Duration::from_secs(2),
        1,
    );
    assert_eq!(
        client
            .block_height(r402_svm::provider::Commitment::Finalized)
            .await
            .expect("block height"),
        55
    );
    assert_eq!(
        client
            .send_transaction(b"wire", &signature)
            .await
            .expect("send"),
        Sent::Accepted
    );
    let seen = methods(port);
    assert!(seen.contains(&"getBlockHeight".to_owned()));
    assert!(seen.contains(&"sendTransaction".to_owned()));
    stop(port).await;
}

#[wasm_bindgen_test]
async fn svm_identity_mismatch_quarantines_the_endpoint() {
    let wrong = "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z1111111111111";
    let config = format!(r#"{{"mechanism":"svm","genesis":"{wrong}"}}"#);
    let port = start(&config).await;
    let client = svm_client(vec![endpoint(port)], Duration::from_secs(2), 0);
    let fault = client
        .block_height(r402_svm::provider::Commitment::Finalized)
        .await
        .expect_err("wrong chain");
    assert_eq!(fault.kind(), FaultKind::ChainIdentity);
    let signature = Signature::from([7; 64]);
    assert_eq!(
        client
            .send_transaction(b"wire", &signature)
            .await
            .expect("send outcome"),
        Sent::Refused
    );
    assert_eq!(methods(port), ["getGenesisHash"]);
    stop(port).await;
}

#[wasm_bindgen_test]
async fn svm_timeout_is_a_timeout_fault() {
    let port = start(r#"{"mechanism":"svm","delayMs":300}"#).await;
    let client = svm_client(vec![endpoint(port)], Duration::from_millis(50), 0);
    let fault = client
        .block_height(r402_svm::provider::Commitment::Finalized)
        .await
        .expect_err("timeout");
    assert_eq!(fault.kind(), FaultKind::Timeout);
    stop(port).await;
}
