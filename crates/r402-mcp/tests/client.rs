//! Buyer-side MCP wrapper behavior tests over newline-framed JSON-RPC.

#![cfg(feature = "client")]
#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::significant_drop_tightening,
    clippy::type_complexity,
    reason = "test assertions"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_client::{Budget, Client, Policy};
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::network::Network;
use r402_core::time::UnixTime;
use r402_core::version::X402Version;
use r402_core::wire::{
    Message as _, PaymentPayload, PaymentRequired, ResourceInfo, SettleResponse,
};
use r402_mcp::meta::{PAYMENT_META_KEY, attach_settlement, payment_required_result};
use r402_mcp::{PayError, PayingClient};
use r402_testkit::fake::{FakeClient, NETWORK};
use r402_testkit::time::ManualClock;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, RequestMetaObject};
use rmcp::service::{RunningService, serve_directly};
use rmcp::{RoleClient, ServiceError};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::task::JoinHandle;

const HOST: &str = "mcp-test";

fn resource() -> ResourceInfo {
    ResourceInfo {
        url: "mcp://tool/paid".to_owned(),
        description: Some("paid tool".to_owned()),
        mime_type: Some("application/json".to_owned()),
        service_name: None,
        tags: None,
        icon_url: None,
    }
}

fn required() -> PaymentRequired {
    PaymentRequired {
        x402_version: X402Version,
        error: Some("Payment required to access this resource".to_owned()),
        resource: resource(),
        accepts: vec![r402_testkit::fake::requirements().unwrap()],
        extensions: None,
    }
}

fn required_result() -> CallToolResult {
    payment_required_result(&required()).unwrap()
}

fn success_result(text: &str) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.to_owned())])
}

fn malformed_required_result() -> CallToolResult {
    let mut result = required_result();
    let malformed = json!({
        "x402Version": 2,
        "accepts": "not-an-array"
    });
    result.structured_content = Some(malformed.clone());
    result.content = vec![ContentBlock::text(malformed.to_string())];
    result
}

fn network() -> Network {
    NETWORK.parse().unwrap()
}

fn successful_receipt() -> SettleResponse {
    SettleResponse {
        success: true,
        error_reason: None,
        error_message: None,
        payer: Some("payer".to_owned()),
        transaction: "tx-success".to_owned(),
        network: network(),
        amount: Some(Amount::from(1_000_u64)),
        extensions: None,
        extra: None,
    }
}

fn failed_receipt(transaction: &str) -> SettleResponse {
    let mut receipt = SettleResponse::failure(
        network(),
        &Rejection::new(&ErrorCode::UnexpectedSettleError),
        None,
    );
    transaction.to_owned().clone_into(&mut receipt.transaction);
    receipt
}

fn buyer() -> Arc<Client> {
    buyer_with_policy(Policy::default())
}

fn budgeted_buyer() -> Arc<Client> {
    let key = r402_client::AssetKey {
        network: network(),
        asset: "FAKE".to_owned(),
    };
    let mut limits = BTreeMap::new();
    limits.insert(key, Amount::from(1_000_u128));
    buyer_with_policy(Policy {
        budget: Some(Budget {
            window: Duration::from_secs(60),
            limits,
            max_hosts: 8,
        }),
        ..Policy::default()
    })
}

fn buyer_with_policy(policy: Policy) -> Arc<Client> {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
    Arc::new(
        Client::builder(clock)
            .mechanism(Arc::new(FakeClient::new().unwrap()))
            .policy(policy)
            .build()
            .unwrap(),
    )
}

#[derive(Clone)]
enum Step {
    Reply(CallToolResult),
    Close,
}

struct WireServer {
    calls: Arc<Mutex<Vec<Value>>>,
    _task: JoinHandle<()>,
}

fn steps(
    responses: impl IntoIterator<Item = Step>,
) -> (Arc<Mutex<Vec<Value>>>, Arc<Mutex<VecDeque<Step>>>) {
    (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(responses.into_iter().collect())),
    )
}

async fn serve_wire(
    io: DuplexStream,
    calls: Arc<Mutex<Vec<Value>>>,
    script: Arc<Mutex<VecDeque<Step>>>,
) {
    let (read, mut write) = tokio::io::split(io);
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        calls.lock().unwrap().push(request.clone());
        let Some(step) = script.lock().unwrap().pop_front() else {
            return;
        };
        let Step::Reply(result) = step else {
            return;
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": request.get("id").cloned().unwrap_or(Value::Null),
            "result": serde_json::to_value(result).unwrap(),
        });
        let mut bytes = response.to_string().into_bytes();
        bytes.push(b'\n');
        if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() {
            return;
        }
    }
}

fn connect(
    script: Vec<Step>,
) -> (
    RunningService<RoleClient, ()>,
    PayingClient,
    WireServer,
    Arc<Client>,
) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (calls, script) = steps(script);
    let task = tokio::spawn(serve_wire(server_io, Arc::clone(&calls), script));
    let client_service = serve_directly::<RoleClient, _, _, _, _>((), client_io, None);
    let buyer = buyer();
    let paying = PayingClient::new(client_service.peer().clone(), Arc::clone(&buyer), HOST);
    (
        client_service,
        paying,
        WireServer { calls, _task: task },
        buyer,
    )
}

fn connect_budgeted(
    script: Vec<Step>,
) -> (
    RunningService<RoleClient, ()>,
    PayingClient,
    WireServer,
    Arc<Client>,
) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (calls, script) = steps(script);
    let task = tokio::spawn(serve_wire(server_io, Arc::clone(&calls), script));
    let client_service = serve_directly::<RoleClient, _, _, _, _>((), client_io, None);
    let buyer = budgeted_buyer();
    let paying = PayingClient::new(client_service.peer().clone(), Arc::clone(&buyer), HOST);
    (
        client_service,
        paying,
        WireServer { calls, _task: task },
        buyer,
    )
}

fn params() -> CallToolRequestParams {
    CallToolRequestParams::new("paid")
}

fn payment_meta(call: &Value) -> Option<&Value> {
    call.pointer("/params/_meta/x402~1payment")
}

fn call_count(server: &WireServer) -> usize {
    server.calls.lock().unwrap().len()
}

/// req: MCP-001
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_probe_sends_no_payment() {
    let (_service, paying, server, _buyer) = connect(vec![Step::Reply(success_result("free"))]);

    let result = paying.call_tool(params()).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(call_count(&server), 1);
    let calls = server.calls.lock().unwrap();
    assert!(payment_meta(&calls[0]).is_none());
}

/// req: MCP-003
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_pays_valid_offer_and_retries() {
    let (_service, paying, server, _buyer) = connect(vec![
        Step::Reply(required_result()),
        Step::Reply(success_result("paid")),
    ]);

    let result = paying.call_tool(params()).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(call_count(&server), 2);
    let calls = server.calls.lock().unwrap();
    assert!(payment_meta(&calls[0]).is_none());
    let payload =
        PaymentPayload::from_json(payment_meta(&calls[1]).unwrap().to_string().as_bytes()).unwrap();
    assert_eq!(payload.accepted, required().accepts[0]);
    assert!(payload.payload.contains_key("nonce"));
}

/// req: MCP-004
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_retry_carries_payment_in_meta() {
    let (_service, paying, server, _buyer) = connect(vec![
        Step::Reply(required_result()),
        Step::Reply(success_result("paid")),
    ]);
    let mut params = params();
    params.meta = Some(RequestMetaObject::default());
    params
        .meta
        .as_mut()
        .unwrap()
        .0
        .0
        .insert("caller".to_owned(), Value::from("kept"));

    paying.call_tool(params).await.unwrap();

    let calls = server.calls.lock().unwrap();
    let meta = calls[1]["params"]["_meta"].as_object().unwrap();
    assert!(meta.contains_key(PAYMENT_META_KEY));
    assert_eq!(meta["caller"], Value::from("kept"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepaid_call_passes_through_without_probe() {
    let (_service, paying, server, _buyer) = connect(vec![Step::Reply(success_result("prepaid"))]);
    let mut params = params();
    let mut meta = RequestMetaObject::default();
    meta.0
        .0
        .insert(PAYMENT_META_KEY.to_owned(), json!({"already": "attached"}));
    params.meta = Some(meta);

    let result = paying.call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(call_count(&server), 1);
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        payment_meta(&calls[0]).unwrap(),
        &json!({"already": "attached"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_payment_required_is_an_error() {
    let (_service, paying, _server, _buyer) =
        connect(vec![Step::Reply(malformed_required_result())]);

    let error = paying.call_tool(params()).await.unwrap_err();

    assert!(
        matches!(error, PayError::InvalidPaymentRequired(_)),
        "unexpected error: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payment_selection_failure_is_an_error() {
    let mut required = required_result();
    let mut value = required.structured_content.as_ref().unwrap().clone();
    value["accepts"][0]["scheme"] = Value::from("other");
    required.structured_content = Some(value.clone());
    required.content = vec![ContentBlock::text(value.to_string())];
    let (_service, paying, _server, _buyer) = connect(vec![Step::Reply(required)]);

    let error = paying.call_tool(params()).await.unwrap_err();

    assert!(
        matches!(error, PayError::Payment(_)),
        "unexpected error: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_payment_required_without_receipt_releases_budget() {
    let (_service, paying, _server, client) = connect_budgeted(vec![
        Step::Reply(required_result()),
        Step::Reply(required_result()),
    ]);

    let retry = paying.call_tool(params()).await.unwrap();

    assert_eq!(retry.is_error, Some(true));
    let second = client.pay(HOST, &required()).await;
    assert!(second.is_ok(), "budget must have been released: {second:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_receipt_keeps_budget_committed() {
    let mut settled = required_result();
    attach_settlement(&mut settled, &successful_receipt()).unwrap();
    let (_service, paying, _server, client) =
        connect_budgeted(vec![Step::Reply(required_result()), Step::Reply(settled)]);

    paying.call_tool(params()).await.unwrap();

    let second = client.pay(HOST, &required()).await;
    assert!(second.is_err(), "budget must remain committed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_receipt_without_transaction_releases_budget() {
    let mut refused = required_result();
    attach_settlement(&mut refused, &failed_receipt("")).unwrap();
    let (_service, paying, _server, client) =
        connect_budgeted(vec![Step::Reply(required_result()), Step::Reply(refused)]);

    paying.call_tool(params()).await.unwrap();

    let second = client.pay(HOST, &required()).await;
    assert!(second.is_ok(), "budget must have been released: {second:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_receipt_with_transaction_keeps_budget_committed() {
    let mut refused = required_result();
    attach_settlement(&mut refused, &failed_receipt("tx-unknown")).unwrap();
    let (_service, paying, _server, client) =
        connect_budgeted(vec![Step::Reply(required_result()), Step::Reply(refused)]);

    paying.call_tool(params()).await.unwrap();

    let second = client.pay(HOST, &required()).await;
    assert!(second.is_err(), "budget must remain committed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_transport_failure_keeps_budget_committed() {
    let (_service, paying, server, client) =
        connect_budgeted(vec![Step::Reply(required_result()), Step::Close]);

    let error = paying.call_tool(params()).await.unwrap_err();

    assert!(matches!(
        error,
        PayError::Mcp(ServiceError::TransportClosed)
    ));
    assert_eq!(call_count(&server), 2);
    let second = client.pay(HOST, &required()).await;
    assert!(second.is_err(), "budget must remain committed");
}
