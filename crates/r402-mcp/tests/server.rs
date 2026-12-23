//! Seller-side MCP wrapper behavior tests over in-process JSON-RPC.

#![cfg(feature = "server")]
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
    clippy::type_complexity,
    clippy::assert_is_empty,
    clippy::clone_on_ref_ptr,
    clippy::significant_drop_tightening,
    reason = "test assertions"
)]

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use r402_client::Client;
use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{Fault, Rejection};
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Observation, Prepare, Prepared, SettleContext, Settlement, SettlementKey, TxRef,
};
use r402_core::time::UnixTime;
use r402_core::wire::{
    Message as _, Object, PaymentPayload, PaymentRequest, PaymentRequired, SettleResponse,
};
use r402_facilitator::FacilitatorBuilder;
use r402_mcp::meta::{
    PAYMENT_META_KEY, RequiredProbe, SettlementProbe, attach_payment, payment_required, settlement,
};
use r402_mcp::{Meter, PaymentHandler, Routes};
use r402_server::{FacilitatorPort, ResourceServer};
use r402_testkit::fake::{ChainScript, FakeClient, FakeMechanism, ObserveStep, PrepareStep};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ContentBlock,
    ErrorCode as McpErrorCode, Implementation, InitializeRequestParams, InputRequiredResult,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, RequestMetaObject,
    ServerCapabilities, ServerConfig, ServerPeerInfo, Tool,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RunningService, serve_directly};
use rmcp::{ErrorData as McpError, RoleClient, RoleServer, ServerHandler};
use serde_json::{Value, json};

use common::{InProcess, SystemClock};

const PAID: &str = "paid";
const FREE: &str = "free";
const TOOL_CONTENT: &str = "tool-content";

type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolMode {
    Success,
    ErrorResult,
    HandlerError,
    InputRequired,
}

#[derive(Clone)]
struct ToolHandler {
    calls: Arc<Mutex<Vec<CallToolRequestParams>>>,
    mode: ToolMode,
    on_execute: Option<Hook>,
}

impl ToolHandler {
    fn new(mode: ToolMode, on_execute: Option<Hook>) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            mode,
            on_execute,
        }
    }

    fn success() -> Self {
        Self::new(ToolMode::Success, None)
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

fn tool_result() -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(TOOL_CONTENT)])
}

fn schema() -> JsonObject {
    JsonObject::new()
}

impl ServerHandler for ToolHandler {
    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + MaybeSendFuture + '_ {
        let _ = context;
        self.calls.lock().unwrap().push(request);
        if let Some(hook) = &self.on_execute {
            hook();
        }
        std::future::ready(match self.mode {
            ToolMode::Success => Ok(CallToolResponse::Complete(tool_result())),
            ToolMode::ErrorResult => Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text("tool failed"),
            ]))),
            ToolMode::HandlerError => Err(McpError::new(
                McpErrorCode::INTERNAL_ERROR,
                "tool exploded",
                None,
            )),
            ToolMode::InputRequired => Ok(CallToolResponse::InputRequired(
                InputRequiredResult::from_request_state("opaque-state"),
            )),
        })
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + MaybeSendFuture + '_ {
        let _ = (request, context);
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "delegated",
            "inner tool",
            schema(),
        )])))
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }
}

struct Fixture {
    client: RunningService<RoleClient, ()>,
    _server: RunningService<RoleServer, PaymentHandler<ToolHandler>>,
    inner: ToolHandler,
    chain: Arc<FakeMechanism>,
    resource_server: Arc<ResourceServer>,
}

fn connect(
    inner: ToolHandler,
    resource_server: Arc<ResourceServer>,
    chain: Arc<FakeMechanism>,
    routes: Routes,
) -> Fixture {
    let handler = PaymentHandler::new(inner.clone(), resource_server.clone(), routes);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let client_info = InitializeRequestParams::new(
        ClientCapabilities::default(),
        Implementation::new("mcp-server-test-client", "0.0.0"),
    )
    .with_protocol_version(ProtocolVersion::V_2026_07_28);
    let server_info = ServerPeerInfo::new(
        ProtocolVersion::V_2026_07_28,
        ServerCapabilities::builder().enable_tools().build(),
    );
    let client = serve_directly::<RoleClient, _, _, _, _>((), client_io, Some(server_info));
    let server = serve_directly::<RoleServer, _, _, _, _>(handler, server_io, Some(client_info));
    Fixture {
        client,
        _server: server,
        inner,
        chain,
        resource_server,
    }
}

fn fixture(mode: ToolMode, flow: PaymentFlow, scripts: BTreeMap<String, ChainScript>) -> Fixture {
    fixture_with_hook(mode, flow, scripts, None)
}

fn fixture_with_hook(
    mode: ToolMode,
    flow: PaymentFlow,
    scripts: BTreeMap<String, ChainScript>,
    hook: Option<Hook>,
) -> Fixture {
    let facilitator = common::facilitator(scripts);
    let resource_server = Arc::new(
        common::server_builder(facilitator.port.clone(), false)
            .route(PAID, common::route(PAID, flow))
            .build()
            .unwrap(),
    );
    connect(
        ToolHandler::new(mode, hook),
        resource_server,
        facilitator.chain,
        Routes::new().route(PAID, PAID),
    )
}

fn fixture_with_upto(
    port: Arc<dyn FacilitatorPort>,
    chain: Arc<FakeMechanism>,
    meter: Meter,
) -> Fixture {
    let resource_server = Arc::new(
        common::server_builder(port, true)
            .route(PAID, common::route(PAID, PaymentFlow::Authorization))
            .build()
            .unwrap(),
    );
    connect(
        ToolHandler::success(),
        resource_server,
        chain,
        Routes::new().metered_route(PAID, PAID, meter),
    )
}

async fn buyer_payload(resource_server: &ResourceServer, route: &str) -> PaymentPayload {
    let required = resource_server.payment_required(route).await.unwrap();
    let client = Client::builder(Arc::new(SystemClock))
        .mechanism(Arc::new(FakeClient::new().unwrap()))
        .build()
        .unwrap();
    client
        .pay("mcp-server-test", &required)
        .await
        .unwrap()
        .payload
}

async fn paid_params(resource_server: &ResourceServer, tool: &str) -> CallToolRequestParams {
    let payload = buyer_payload(resource_server, tool).await;
    let mut params = CallToolRequestParams::new(tool.to_owned());
    attach_payment(&mut params, &payload).unwrap();
    params
}

fn meta_value_params(tool: &str, value: Value) -> CallToolRequestParams {
    let mut params = CallToolRequestParams::new(tool.to_owned());
    let mut meta = RequestMetaObject::default();
    meta.0.0.insert(PAYMENT_META_KEY.to_owned(), value);
    params.meta = Some(meta);
    params
}

fn required_of(result: &CallToolResult) -> PaymentRequired {
    PaymentRequired::from_json(
        result
            .structured_content
            .as_ref()
            .unwrap()
            .to_string()
            .as_bytes(),
    )
    .unwrap()
}

fn receipt_of(result: &CallToolResult) -> SettleResponse {
    match settlement(result) {
        SettlementProbe::Receipt(receipt) => receipt,
        other => panic!("expected settlement receipt, got {other:?}"),
    }
}

fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn internal_error_text(result: &CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true));
    result_text(result)
}

fn scripts(script: ChainScript) -> BTreeMap<String, ChainScript> {
    BTreeMap::from([("client-0".to_owned(), script)])
}

fn failed_settlement_fixture() -> Fixture {
    fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        scripts(ChainScript::send(&[ObserveStep::Failed])),
    )
}

/// req: MCP-002, MCP-023
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_missing_payment_returns_payment_required_result() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );

    let result = fixture
        .client
        .peer()
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(true));
    let required = required_of(&result);
    assert_eq!(
        required.error.as_deref(),
        Some("Payment required to access this resource")
    );
    assert!(!required.accepts.is_empty());
    assert_eq!(fixture.inner.call_count(), 0);
    assert!(matches!(settlement(&result), SettlementProbe::Absent));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_malformed_payment_returns_invalid_payload() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );

    let result = fixture
        .client
        .peer()
        .call_tool(meta_value_params(PAID, json!({"not": "a payment"})))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("invalid_payload")
    );
    assert_eq!(fixture.inner.call_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_mismatched_payment_refused() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );
    let mut payload = buyer_payload(&fixture.resource_server, PAID).await;
    payload.accepted.amount = Amount::from(999_u64);
    let mut params = CallToolRequestParams::new(PAID);
    attach_payment(&mut params, &payload).unwrap();

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("invalid_payment_requirements")
    );
    assert_eq!(fixture.inner.call_count(), 0);
    assert_eq!(fixture.chain.prepared("client-0"), 0);
}

/// req: MCP-024
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_verify_failure_returns_reason() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );
    let mut payload = buyer_payload(&fixture.resource_server, PAID).await;
    payload.payload.remove("nonce");
    let mut params = CallToolRequestParams::new(PAID);
    attach_payment(&mut params, &payload).unwrap();

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("invalid_payload")
    );
    assert_eq!(fixture.inner.call_count(), 0);
    assert_eq!(fixture.chain.prepared("client-0"), 0);
}

fn ordering_fixture(flow: PaymentFlow) -> (Fixture, Arc<Mutex<Vec<u32>>>) {
    let count_at_execute = Arc::new(Mutex::new(Vec::new()));
    let count_at_execute_clone = Arc::clone(&count_at_execute);
    let chain_holder = Arc::new(Mutex::new(None::<Arc<FakeMechanism>>));
    let chain_holder_clone = Arc::clone(&chain_holder);
    let hook: Hook = Arc::new(move || {
        let chain = chain_holder_clone.lock().unwrap().clone().unwrap();
        count_at_execute_clone
            .lock()
            .unwrap()
            .push(chain.prepared("client-0"));
    });
    let facilitator = common::facilitator(scripts(ChainScript::confirmed()));
    *chain_holder.lock().unwrap() = Some(facilitator.chain.clone());
    let resource_server = Arc::new(
        common::server_builder(facilitator.port.clone(), false)
            .route(PAID, common::route(PAID, flow))
            .build()
            .unwrap(),
    );
    let fixture = connect(
        ToolHandler::new(ToolMode::Success, Some(hook)),
        resource_server,
        facilitator.chain,
        Routes::new().route(PAID, PAID),
    );
    (fixture, count_at_execute)
}

/// req: MCP-005
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_paid_call_verifies_executes_settles() {
    let (fixture, count_at_execute) = ordering_fixture(PaymentFlow::Authorization);
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(fixture.inner.call_count(), 1);
    assert_eq!(count_at_execute.lock().unwrap().as_slice(), &[0]);
    assert_eq!(fixture.chain.prepared("client-0"), 1);
    assert_eq!(fixture.chain.landed("client-0"), 1);
    assert!(receipt_of(&result).success);
}

/// req: MCP-005
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_upfront_settles_before_execution() {
    let (fixture, count_at_execute) = ordering_fixture(PaymentFlow::Upfront);
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(count_at_execute.lock().unwrap().as_slice(), &[1]);
    assert_eq!(fixture.chain.prepared("client-0"), 1);
    assert!(receipt_of(&result).success);
}

/// req: MCP-006
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_successful_settlement_attaches_receipt() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        scripts(ChainScript::confirmed()),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    let receipt = receipt_of(&result);
    assert!(receipt.success);
    assert!(!receipt.transaction.is_empty());
    assert_eq!(result_text(&result), TOOL_CONTENT);
}

/// req: MCP-020
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_settlement_failure_is_error_result() {
    let fixture = failed_settlement_fixture();
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert!(matches!(
        payment_required(&result),
        RequiredProbe::Required(_)
    ));
}

/// req: MCP-021
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_settlement_failure_shape_matches_payment_required() {
    let fixture = failed_settlement_fixture();
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert!(result.structured_content.as_ref().unwrap().is_object());
    assert_eq!(result.content.len(), 1);
    let text = result_text(&result);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        *result.structured_content.as_ref().unwrap()
    );
}

/// req: MCP-022
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_settlement_failure_withholds_tool_content() {
    let fixture = failed_settlement_fixture();
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(fixture.inner.call_count(), 1);
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains(TOOL_CONTENT)
    );
}

/// req: MCP-025
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_settlement_failure_carries_failure_details() {
    let fixture = failed_settlement_fixture();
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    let required = required_of(&result);
    assert_eq!(
        required.error.as_deref(),
        Some("Payment settlement failed: invalid_transaction_state")
    );
    let receipt = receipt_of(&result);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("invalid_transaction_state")
    );
    assert!(!receipt.transaction.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_pending_settlement_withholds_content_and_attaches_receipt() {
    let mut config = common::facilitator_config();
    config.settle_timeout = std::time::Duration::from_millis(60);
    let facilitator =
        common::facilitator_with_config(scripts(ChainScript::send(&[ObserveStep::Hang])), config);
    let resource_server = Arc::new(
        common::server_builder(facilitator.port.clone(), false)
            .route(PAID, common::route(PAID, PaymentFlow::Authorization))
            .build()
            .unwrap(),
    );
    let fixture = connect(
        ToolHandler::success(),
        resource_server,
        facilitator.chain,
        Routes::new().route(PAID, PAID),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains(TOOL_CONTENT)
    );
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("Payment settlement failed: settlement_pending")
    );
    let receipt = receipt_of(&result);
    assert!(!receipt.success);
    assert_eq!(receipt.error_reason.as_deref(), Some("settlement_pending"));
    assert!(!receipt.transaction.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_error_abandons_payment_without_settlement() {
    let fixture = fixture(
        ToolMode::ErrorResult,
        PaymentFlow::Authorization,
        scripts(ChainScript::confirmed()),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(result_text(&result), "tool failed");
    assert!(matches!(settlement(&result), SettlementProbe::Absent));
    assert_eq!(fixture.chain.prepared("client-0"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_error_abandons_payment_without_settlement() {
    let fixture = fixture(
        ToolMode::HandlerError,
        PaymentFlow::Authorization,
        scripts(ChainScript::confirmed()),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let error = fixture.client.peer().call_tool(params).await.unwrap_err();

    assert!(matches!(error, rmcp::ServiceError::McpError(_)));
    assert_eq!(fixture.chain.prepared("client-0"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_complete_mrtr_passes_through_and_abandons_payment() {
    let fixture = fixture(
        ToolMode::InputRequired,
        PaymentFlow::Authorization,
        scripts(ChainScript::confirmed()),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let response = fixture.client.peer().call_tool_once(params).await.unwrap();

    assert!(matches!(response, CallToolResponse::InputRequired(_)));
    assert_eq!(fixture.chain.prepared("client-0"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_fault_maps_to_internal_error_result() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        scripts(ChainScript {
            prepare: PrepareStep::Fault,
            submit: Vec::new(),
            observe: Vec::new(),
        }),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(internal_error_text(&result), "Internal Server Error");
    assert!(matches!(settlement(&result), SettlementProbe::Absent));
    assert_eq!(fixture.inner.call_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_route_maps_to_internal_error_result() {
    let facilitator = common::facilitator(BTreeMap::new());
    let resource_server = Arc::new(
        common::server_builder(facilitator.port.clone(), false)
            .route(PAID, common::route(PAID, PaymentFlow::Authorization))
            .build()
            .unwrap(),
    );
    let fixture = connect(
        ToolHandler::success(),
        resource_server,
        facilitator.chain,
        Routes::new().route(PAID, "missing-route"),
    );

    let result = fixture
        .client
        .peer()
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(internal_error_text(&result), "Internal Server Error");
    assert_eq!(fixture.inner.call_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpriced_tool_passes_through_without_payment_logic() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );

    let result = fixture
        .client
        .peer()
        .call_tool(CallToolRequestParams::new(FREE))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(result_text(&result), TOOL_CONTENT);
    assert_eq!(fixture.inner.call_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_tool_methods_delegate_to_inner_handler() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Authorization,
        BTreeMap::new(),
    );

    let tools = fixture.client.peer().list_tools(None).await.unwrap();

    assert_eq!(tools.tools.len(), 1);
    assert_eq!(tools.tools[0].name, "delegated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upfront_refusal_attaches_failed_receipt_and_skips_tool() {
    let fixture = fixture(
        ToolMode::Success,
        PaymentFlow::Upfront,
        scripts(ChainScript {
            prepare: PrepareStep::Reject,
            submit: Vec::new(),
            observe: Vec::new(),
        }),
    );
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(fixture.inner.call_count(), 0);
    let receipt = receipt_of(&result);
    assert!(!receipt.success);
    assert_eq!(receipt.error_reason.as_deref(), Some("insufficient_funds"));
}

struct RecordingMechanism {
    inner: Arc<FakeMechanism>,
    amounts: Arc<Mutex<Vec<Amount>>>,
}

impl FacilitatorMechanism for RecordingMechanism {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn family(&self) -> &NetworkPattern {
        self.inner.family()
    }

    fn kind_extra(&self, network: &Network) -> Option<Object> {
        self.inner.kind_extra(network)
    }

    fn signers(&self, network: &Network) -> Vec<String> {
        self.inner.signers(network)
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        self.inner.verify(request, ctx)
    }

    fn settlement(&self) -> &dyn Settlement {
        self
    }
}

impl Settlement for RecordingMechanism {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        self.inner.settlement().key(request)
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        self.inner.settlement().valid_until(request)
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        self.amounts
            .lock()
            .unwrap()
            .push(request.payment_requirements.amount.clone());
        self.inner.settlement().prepare(request, ctx)
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        self.inner.settlement().submit(prepared, ctx)
    }

    fn observe<'a>(
        &'a self,
        tx: &'a TxRef,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        self.inner.settlement().observe(tx, ctx)
    }
}

fn recording_facilitator() -> (
    Arc<dyn FacilitatorPort>,
    Arc<FakeMechanism>,
    Arc<Mutex<Vec<Amount>>>,
) {
    let chain = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let amounts = Arc::new(Mutex::new(Vec::new()));
    let mechanism = Arc::new(RecordingMechanism {
        inner: chain.clone(),
        amounts: amounts.clone(),
    });
    let clock: Arc<dyn r402_core::time::Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(r402_core::ledger::MemoryLedger::new(1024, clock));
    let facilitator_mechanism: Arc<dyn FacilitatorMechanism> = mechanism;
    let engine = FacilitatorBuilder::new(common::runtime(), ledger)
        .config(common::facilitator_config())
        .register(
            [NetworkPattern::Exact(common::network())],
            facilitator_mechanism,
        )
        .build()
        .unwrap();
    (Arc::new(InProcess(engine)), chain, amounts)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meter_hook_computes_upto_settlement_amount() {
    let (port, chain, amounts) = recording_facilitator();
    let meter_calls = Arc::new(Mutex::new(Vec::new()));
    let meter_calls_clone = Arc::clone(&meter_calls);
    let meter: Meter = Arc::new(move |arguments, result| {
        meter_calls_clone
            .lock()
            .unwrap()
            .push((arguments.cloned(), result.is_error));
        Some(Amount::from(7_u64))
    });
    let fixture = fixture_with_upto(port, chain, meter);
    let mut params = paid_params(&fixture.resource_server, PAID).await;
    params.arguments = Some(JsonObject::from_iter([("units".to_owned(), 7.into())]));

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(amounts.lock().unwrap().as_slice(), &[Amount::from(7_u64)]);
    let calls = meter_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0.as_ref().unwrap()["units"], Value::from(7));
    assert_eq!(calls[0].1, Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn meter_amount_above_maximum_maps_to_internal_error() {
    let (port, chain, amounts) = recording_facilitator();
    let meter: Meter = Arc::new(|_arguments, _result| Some(Amount::from(1_001_u64)));
    let fixture = fixture_with_upto(port, chain, meter);
    let params = paid_params(&fixture.resource_server, PAID).await;

    let result = fixture.client.peer().call_tool(params).await.unwrap();

    assert_eq!(internal_error_text(&result), "Internal Server Error");
    assert!(matches!(settlement(&result), SettlementProbe::Absent));
    assert!(amounts.lock().unwrap().is_empty());
}
