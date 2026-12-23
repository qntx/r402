//! End-to-end MCP payment tests over a real rmcp client/server handshake.

#![cfg(all(feature = "client", feature = "server"))]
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
    clippy::assert_is_empty,
    clippy::clone_on_ref_ptr,
    clippy::significant_drop_tightening,
    reason = "test assertions"
)]

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_client::Client;
use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::Fault;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::network::NetworkPattern;
use r402_core::settlement::ClaimantKey;
use r402_core::time::Clock;
use r402_core::wire::{
    Message as _, PaymentRequest, PaymentRequired, SettleResponse, SupportedResponse,
    VerifyResponse,
};
use r402_facilitator::{Facilitator, FacilitatorBuilder, RouterConfig};
use r402_http::{RemoteConfig, RemoteFacilitator};
use r402_mcp::meta::{SettlementProbe, attach_payment, settlement};
use r402_mcp::{Meter, PayingClient, PaymentHandler};
use r402_server::{FacilitatorPort, ResourceServer};
use r402_testkit::fake::{
    ChainScript, FakeClient, FakeMechanism, ObserveStep, PrepareStep, SubmitStep,
};
use r402_transport::ReqwestTransport;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{MaybeSendFuture, RequestContext, RunningService, serve_client, serve_server};
use rmcp::{ErrorData as McpError, RoleClient, RoleServer, ServerHandler};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use common::{InProcess, SystemClock, TokioRuntime};

const PAID: &str = "paid";
const TOOL_CONTENT: &str = "tool-content";
const HOST: &str = "mcp-e2e";

#[derive(Clone)]
struct ToolHandler {
    calls: Arc<Mutex<Vec<CallToolRequestParams>>>,
}

impl ToolHandler {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl ServerHandler for ToolHandler {
    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + MaybeSendFuture + '_ {
        let _ = context;
        self.calls.lock().unwrap().push(request);
        std::future::ready(Ok(CallToolResponse::Complete(CallToolResult::success(
            vec![ContentBlock::text(TOOL_CONTENT)],
        ))))
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + MaybeSendFuture + '_ {
        let _ = (request, context);
        std::future::ready(Ok(ListToolsResult::default()))
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[derive(Clone, Copy)]
enum Variant {
    InProcess,
    Remote,
}

/// Test-only facilitator port whose inner engine can be replaced to model a
/// facilitator restart while the resource server keeps one port object.
struct SwapPort {
    inner: Mutex<Arc<dyn FacilitatorPort>>,
}

impl SwapPort {
    fn new(port: Arc<dyn FacilitatorPort>) -> Self {
        Self {
            inner: Mutex::new(port),
        }
    }

    fn replace(&self, port: Arc<dyn FacilitatorPort>) {
        *self.inner.lock().unwrap() = port;
    }

    fn current(&self) -> Arc<dyn FacilitatorPort> {
        self.inner.lock().unwrap().clone()
    }
}

impl FacilitatorPort for SwapPort {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        let port = self.current();
        Box::pin(async move { port.verify(request).await })
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        let port = self.current();
        Box::pin(async move { port.settle(request, claimant).await })
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        let port = self.current();
        Box::pin(async move { port.supported().await })
    }
}

struct Harness {
    paying: PayingClient,
    _client: RunningService<RoleClient, ()>,
    _server: RunningService<RoleServer, PaymentHandler<ToolHandler>>,
    inner: ToolHandler,
    chain: Arc<FakeMechanism>,
    resource_server: Arc<ResourceServer>,
    _facilitator_task: Option<JoinHandle<()>>,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("loopback test client")
}

fn buyer() -> Arc<Client> {
    Arc::new(
        Client::builder(Arc::new(SystemClock))
            .mechanism(Arc::new(FakeClient::new().unwrap()))
            .build()
            .unwrap(),
    )
}

fn engine(
    chain: Arc<FakeMechanism>,
    ledger: Arc<r402_core::ledger::MemoryLedger>,
    config: r402_facilitator::Config,
) -> Facilitator {
    let mechanism: Arc<dyn FacilitatorMechanism> = chain;
    FacilitatorBuilder::new(common::runtime(), ledger)
        .config(config)
        .register([NetworkPattern::Exact(common::network())], mechanism)
        .build()
        .unwrap()
}

async fn serve_facilitator(engine: Facilitator) -> (JoinHandle<()>, u16) {
    let router = r402_facilitator::router(
        engine,
        RouterConfig {
            request_timeout: Duration::from_millis(500),
            authorize: None,
        },
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (task, port)
}

fn remote_port(url: &str) -> RemoteFacilitator {
    RemoteFacilitator::new(
        url.parse().unwrap(),
        Arc::new(ReqwestTransport::with_client(http())),
        Arc::new(TokioRuntime),
        RemoteConfig {
            verify_timeout: Duration::from_millis(300),
            settle_timeout: Duration::from_millis(900),
            supported_timeout: Duration::from_millis(300),
            retries: 0,
            retry_delay: Duration::from_millis(10),
        },
    )
}

async fn connect(
    resource_server: Arc<ResourceServer>,
    inner: ToolHandler,
    chain: Arc<FakeMechanism>,
    routes: r402_mcp::Routes,
    facilitator_task: Option<JoinHandle<()>>,
) -> Harness {
    let handler = PaymentHandler::new(inner.clone(), resource_server.clone(), routes);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move { serve_server(handler, server_io).await });
    let client = serve_client((), client_io).await.unwrap();
    let server = server_task.await.unwrap().unwrap();
    let paying = PayingClient::new(client.peer().clone(), buyer(), HOST);
    Harness {
        paying,
        _client: client,
        _server: server,
        inner,
        chain,
        resource_server,
        _facilitator_task: facilitator_task,
    }
}

async fn harness_inner(
    variant: Variant,
    flow: PaymentFlow,
    upto: bool,
    scripts: BTreeMap<String, ChainScript>,
    config: r402_facilitator::Config,
    meter: Option<Meter>,
) -> Harness {
    let chain = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(r402_core::ledger::MemoryLedger::new(1024, clock));
    let engine = engine(chain.clone(), ledger, config);
    let (port, facilitator_task) = match variant {
        Variant::InProcess => {
            let port: Arc<dyn FacilitatorPort> = Arc::new(InProcess(engine));
            (port, None)
        }
        Variant::Remote => {
            let (task, listen_port) = serve_facilitator(engine).await;
            let url = format!("http://127.0.0.1:{listen_port}/");
            let port: Arc<dyn FacilitatorPort> = Arc::new(remote_port(&url));
            (port, Some(task))
        }
    };
    let resource_server = Arc::new(
        common::server_builder(port, upto)
            .route(PAID, common::route(PAID, flow))
            .build()
            .unwrap(),
    );
    let routes = meter.map_or_else(
        || r402_mcp::Routes::new().route(PAID, PAID),
        |meter| r402_mcp::Routes::new().metered_route(PAID, PAID, meter),
    );
    connect(
        resource_server,
        ToolHandler::new(),
        chain,
        routes,
        facilitator_task,
    )
    .await
}

async fn harness(
    variant: Variant,
    flow: PaymentFlow,
    scripts: BTreeMap<String, ChainScript>,
) -> Harness {
    harness_inner(
        variant,
        flow,
        false,
        scripts,
        common::facilitator_config(),
        None,
    )
    .await
}

fn scripts(script: ChainScript) -> BTreeMap<String, ChainScript> {
    BTreeMap::from([("client-0".to_owned(), script)])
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

async fn paid_tool_call(variant: Variant, flow: PaymentFlow) {
    let harness = harness(variant, flow, scripts(ChainScript::confirmed())).await;

    let result = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(false));
    assert_eq!(result_text(&result), TOOL_CONTENT);
    let receipt = receipt_of(&result);
    assert!(receipt.success);
    assert!(!receipt.transaction.is_empty());
    assert_eq!(harness.inner.call_count(), 1);
    assert_eq!(harness.chain.prepared("client-0"), 1);
    assert_eq!(harness.chain.landed("client-0"), 1);
}

/// Chained probe → payment-required extraction → payload → retry → verify/execute/settle → receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paid_tool_call_end_to_end() {
    paid_tool_call(Variant::InProcess, PaymentFlow::Authorization).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paid_tool_call_end_to_end_remote_facilitator() {
    paid_tool_call(Variant::Remote, PaymentFlow::Authorization).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upfront_paid_tool_call_end_to_end() {
    paid_tool_call(Variant::InProcess, PaymentFlow::Upfront).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upfront_paid_tool_call_end_to_end_remote_facilitator() {
    paid_tool_call(Variant::Remote, PaymentFlow::Upfront).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upto_metered_flow_end_to_end() {
    let meter: Meter = Arc::new(|arguments, _result| {
        assert_eq!(
            arguments.and_then(|arguments| arguments.get("units")),
            Some(&serde_json::Value::from(7))
        );
        Some(Amount::from(7_u64))
    });
    let harness = harness_inner(
        Variant::InProcess,
        PaymentFlow::Authorization,
        true,
        scripts(ChainScript::confirmed()),
        common::facilitator_config(),
        Some(meter),
    )
    .await;
    let mut params = CallToolRequestParams::new(PAID);
    params.arguments = Some(rmcp::model::JsonObject::from_iter([(
        "units".to_owned(),
        7.into(),
    )]));

    let result = harness.paying.call_tool(params).await.unwrap();

    assert_eq!(result.is_error, Some(false));
    assert!(receipt_of(&result).success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_refusal_end_to_end() {
    let harness = harness(
        Variant::InProcess,
        PaymentFlow::Authorization,
        scripts(ChainScript {
            prepare: PrepareStep::Reject,
            submit: Vec::new(),
            observe: Vec::new(),
        }),
    )
    .await;

    let result = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("Payment settlement failed: insufficient_funds")
    );
    let receipt = receipt_of(&result);
    assert!(!receipt.success);
    assert_eq!(receipt.error_reason.as_deref(), Some("insufficient_funds"));
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains(TOOL_CONTENT)
    );
    assert_eq!(harness.inner.call_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_settlement_end_to_end() {
    let mut config = common::facilitator_config();
    config.settle_timeout = Duration::from_millis(60);
    let harness = harness_inner(
        Variant::InProcess,
        PaymentFlow::Authorization,
        false,
        scripts(ChainScript::send(&[ObserveStep::Hang])),
        config,
        None,
    )
    .await;

    let result = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        required_of(&result).error.as_deref(),
        Some("Payment settlement failed: settlement_pending")
    );
    let receipt = receipt_of(&result);
    assert!(!receipt.success);
    assert_eq!(receipt.error_reason.as_deref(), Some("settlement_pending"));
    assert!(!receipt.transaction.is_empty());
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains(TOOL_CONTENT)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_fault_end_to_end() {
    let harness = harness(
        Variant::InProcess,
        PaymentFlow::Authorization,
        scripts(ChainScript {
            prepare: PrepareStep::Fault,
            submit: Vec::new(),
            observe: Vec::new(),
        }),
    )
    .await;

    let result = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(true));
    assert_eq!(result_text(&result), "Internal Server Error");
    assert!(matches!(settlement(&result), SettlementProbe::Absent));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_settlement_is_refused_without_redelivery() {
    let harness = harness(
        Variant::InProcess,
        PaymentFlow::Upfront,
        scripts(ChainScript::confirmed()),
    )
    .await;
    let first = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();
    assert!(receipt_of(&first).success);
    assert_eq!(harness.inner.call_count(), 1);

    let required = harness
        .resource_server
        .payment_required(PAID)
        .await
        .unwrap();
    let replay_client = Client::builder(Arc::new(SystemClock))
        .mechanism(Arc::new(FakeClient::new().unwrap()))
        .build()
        .unwrap();
    let replay = replay_client.pay(HOST, &required).await.unwrap();
    let mut params = CallToolRequestParams::new(PAID);
    attach_payment(&mut params, &replay.payload).unwrap();

    let second = harness.paying.call_tool(params).await.unwrap();

    assert_eq!(second.is_error, Some(true));
    assert_eq!(harness.inner.call_count(), 1);
    let receipt = receipt_of(&second);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("duplicate_settlement")
    );
    assert!(!receipt.transaction.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_facilitator_reconciles_duplicate_through_shared_ledger() {
    let chain = Arc::new(
        FakeMechanism::new(scripts(ChainScript {
            prepare: PrepareStep::Sign,
            submit: vec![SubmitStep::FaultLanded],
            observe: vec![ObserveStep::NotYet, ObserveStep::Confirmed],
        }))
        .unwrap(),
    );
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(r402_core::ledger::MemoryLedger::new(1024, clock));
    let mut config = common::facilitator_config();
    config.settle_timeout = Duration::from_millis(40);
    let first_engine = engine(chain.clone(), ledger.clone(), config);
    let first_port: Arc<dyn FacilitatorPort> = Arc::new(InProcess(first_engine));
    let swap = Arc::new(SwapPort::new(first_port));
    let resource_server = Arc::new(
        common::server_builder(swap.clone(), false)
            .route(PAID, common::route(PAID, PaymentFlow::Upfront))
            .build()
            .unwrap(),
    );
    let routes = r402_mcp::Routes::new().route(PAID, PAID);
    let harness = connect(
        resource_server,
        ToolHandler::new(),
        chain.clone(),
        routes,
        None,
    )
    .await;

    let first = harness
        .paying
        .call_tool(CallToolRequestParams::new(PAID))
        .await
        .unwrap();
    assert!(receipt_of(&first).success);
    assert_eq!(harness.inner.call_count(), 1);

    // Replace the facilitator engine while retaining its ledger, then replay
    // the same payment through the real MCP transport. The restarted engine
    // reconciles the completed write-ahead record instead of settling again.
    let restarted_engine = engine(chain.clone(), ledger, config);
    let restarted_port: Arc<dyn FacilitatorPort> = Arc::new(InProcess(restarted_engine));
    swap.replace(restarted_port);
    let required = harness
        .resource_server
        .payment_required(PAID)
        .await
        .unwrap();
    let replay_client = Client::builder(Arc::new(SystemClock))
        .mechanism(Arc::new(FakeClient::new().unwrap()))
        .build()
        .unwrap();
    let replay = replay_client.pay(HOST, &required).await.unwrap();
    let mut params = CallToolRequestParams::new(PAID);
    attach_payment(&mut params, &replay.payload).unwrap();

    let second = harness.paying.call_tool(params).await.unwrap();

    assert_eq!(second.is_error, Some(true));
    assert_eq!(harness.inner.call_count(), 1);
    let receipt = receipt_of(&second);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("duplicate_settlement")
    );
    assert!(!receipt.transaction.is_empty());
}
