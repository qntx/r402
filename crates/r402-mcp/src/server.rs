//! The seller-side MCP server handler.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use r402_core::amount::Amount;
use r402_core::error::ErrorCode;
use r402_core::wire::{PaymentRequired, SettleResponse};
use r402_server::{Authorized, Begin, ResourceServer, Settled, Settlement};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    CancelledNotificationParam, CompleteRequestParams, CompleteResult, ContentBlock,
    CustomNotification, CustomRequest, CustomResult, DiscoverResult, GetPromptRequestParams,
    GetPromptResponse, GetSkillRequestParams, GetSkillResult, GetTaskParams, GetTaskResult,
    InitializeRequestParams, InitializeResult, JsonObject, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListSkillsResult, ListToolsResult,
    PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult, ReadResourceRequestParams,
    ReadResourceResponse, ServerConfig, SubscriptionFilter, Tool, UpdateTaskParams,
};
#[allow(
    deprecated,
    reason = "rmcp keeps legacy logging and subscription request types in ServerHandler"
)]
use rmcp::model::{SetLevelRequestParams, SubscribeRequestParams, UnsubscribeRequestParams};
use rmcp::service::{MaybeSendFuture, NotificationContext, RequestContext, SubscriptionContext};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};

use crate::meta::{attach_settlement, payment_required_result};

/// The MCP transport's missing-payment text from the specification example.
const MISSING_PAYMENT_ERROR: &str = "Payment required to access this resource";

/// A meter hook computing the actual settle amount for an upto flow.
///
/// The hook receives the tool arguments and the successful tool result. Its
/// counterpart in the HTTP transport is `r402_http::SettleAmount`. Returning
/// `None` settles the requirements amount unchanged.
pub type Meter = Arc<dyn Fn(Option<&JsonObject>, &CallToolResult) -> Option<Amount> + Send + Sync>;

#[derive(Clone)]
struct Binding {
    route: String,
    meter: Option<Meter>,
}

/// Exact tool-name bindings of priced resources.
#[derive(Clone, Default)]
pub struct Routes {
    exact: BTreeMap<String, Binding>,
}

impl fmt::Debug for Routes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Routes")
            .field("tools", &self.exact.len())
            .finish_non_exhaustive()
    }
}

impl Routes {
    /// An empty route table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds a tool name to a resource-server route.
    #[must_use]
    pub fn route(mut self, tool: impl Into<String>, route: impl Into<String>) -> Self {
        self.exact.insert(
            tool.into(),
            Binding {
                route: route.into(),
                meter: None,
            },
        );
        self
    }

    /// Binds a tool name to a resource-server route with a meter hook for
    /// upto flows.
    #[must_use]
    pub fn metered_route(
        mut self,
        tool: impl Into<String>,
        route: impl Into<String>,
        meter: Meter,
    ) -> Self {
        self.exact.insert(
            tool.into(),
            Binding {
                route: route.into(),
                meter: Some(meter),
            },
        );
        self
    }

    fn lookup(&self, tool: &str) -> Option<&Binding> {
        self.exact.get(tool)
    }
}

/// A [`ServerHandler`] pricing exact tools.
pub struct PaymentHandler<H> {
    inner: H,
    server: Arc<ResourceServer>,
    routes: Routes,
}

impl<H> fmt::Debug for PaymentHandler<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PaymentHandler")
            .field("server", &self.server)
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

impl<H> PaymentHandler<H> {
    /// Creates the payment handler wrapper.
    #[must_use]
    pub const fn new(inner: H, server: Arc<ResourceServer>, routes: Routes) -> Self {
        Self {
            inner,
            server,
            routes,
        }
    }
}

fn internal_error_result() -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text("Internal Server Error")])
}

fn required_tool_result(
    required: &PaymentRequired,
    settlement: Option<&SettleResponse>,
) -> CallToolResult {
    let Ok(mut result) = payment_required_result(required) else {
        return internal_error_result();
    };
    if let Some(settlement) = settlement
        && attach_settlement(&mut result, settlement).is_err()
    {
        return internal_error_result();
    }
    result
}

fn with_receipt(mut result: CallToolResult, receipt: &SettleResponse) -> CallToolResult {
    if attach_settlement(&mut result, receipt).is_err() {
        internal_error_result()
    } else {
        result
    }
}

async fn settlement_failure_result(
    server: &ResourceServer,
    route: &str,
    settlement: &SettleResponse,
) -> CallToolResult {
    let Ok(mut required) = server.payment_required(route).await else {
        return internal_error_result();
    };
    let reason = settlement
        .error_reason
        .as_deref()
        .unwrap_or(ErrorCode::UnexpectedSettleError.as_str());
    required.error = Some(format!("Payment settlement failed: {reason}"));
    required_tool_result(&required, Some(settlement))
}

async fn authorized_tool_call<H: ServerHandler>(
    inner: &H,
    server: &ResourceServer,
    binding: &Binding,
    authorized: Authorized,
    request: CallToolRequestParams,
    context: RequestContext<RoleServer>,
) -> Result<CallToolResponse, McpError> {
    let tool = request.name.to_string();
    let arguments = request.arguments.clone();
    let response = match inner.call_tool(request, context).await {
        Ok(response) => response,
        Err(error) => {
            authorized.abandon();
            return Err(error);
        }
    };
    let CallToolResponse::Complete(result) = response else {
        authorized.abandon();
        return Ok(response);
    };
    if result.is_error == Some(true) {
        authorized.abandon();
        return Ok(CallToolResponse::Complete(result));
    }

    let amount = binding
        .meter
        .as_ref()
        .and_then(|meter| meter(arguments.as_ref(), &result));
    let settlement = match authorized.settle(amount).await {
        Ok(settlement) => settlement,
        Err(_error) => {
            tracing::error!(
                tool = %tool,
                route = %binding.route,
                "settle-time amount rejected"
            );
            return Ok(CallToolResponse::Complete(internal_error_result()));
        }
    };
    match settlement {
        Settlement::Settled(receipt) => {
            Ok(CallToolResponse::Complete(with_receipt(result, &receipt)))
        }
        Settlement::Refused(settlement) | Settlement::Pending(settlement) => {
            Ok(CallToolResponse::Complete(
                settlement_failure_result(server, &binding.route, &settlement).await,
            ))
        }
        Settlement::Fault(_) => Ok(CallToolResponse::Complete(internal_error_result())),
    }
}

async fn settled_tool_call<H: ServerHandler>(
    inner: &H,
    settled: Settled,
    request: CallToolRequestParams,
    context: RequestContext<RoleServer>,
) -> Result<CallToolResponse, McpError> {
    let receipt = settled.receipt().clone();
    let response = inner.call_tool(request, context).await?;
    match response {
        CallToolResponse::Complete(result) => {
            Ok(CallToolResponse::Complete(with_receipt(result, &receipt)))
        }
        response => Ok(response),
    }
}

#[allow(
    deprecated,
    reason = "rmcp keeps legacy subscribe methods in ServerHandler; delegation covers the whole trait"
)]
impl<H: ServerHandler> ServerHandler for PaymentHandler<H> {
    fn ping(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.ping(context)
    }

    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.initialize(request, context)
    }

    fn negotiate_initialize(
        &self,
        request: &InitializeRequestParams,
    ) -> Result<InitializeResult, McpError> {
        self.inner.negotiate_initialize(request)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        self.inner.supported_protocol_versions()
    }

    fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<DiscoverResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.discover(context)
    }

    fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CompleteResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.complete(request, context)
    }

    fn set_level(
        &self,
        request: SetLevelRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.set_level(request, context)
    }

    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetPromptResponse, McpError>> + MaybeSendFuture + '_ {
        self.inner.get_prompt(request, context)
    }

    fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.list_prompts(request, context)
    }

    fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.list_resources(request, context)
    }

    fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourceTemplatesResult, McpError>> + MaybeSendFuture + '_
    {
        self.inner.list_resource_templates(request, context)
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, McpError>> + MaybeSendFuture + '_ {
        self.inner.read_resource(request, context)
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        self.inner.accepted_subscription_filter(requested)
    }

    fn listen(
        &self,
        context: SubscriptionContext,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.listen(context)
    }

    fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.subscribe(request, context)
    }

    fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.unsubscribe(request, context)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let Some(binding) = self.routes.lookup(&request.name).cloned() else {
            return self.inner.call_tool(request, context).await;
        };
        let presented = crate::meta::presented_payment(&context.meta);
        match self.server.begin(&binding.route, presented).await {
            Begin::Required(mut required) => {
                required.error = Some(MISSING_PAYMENT_ERROR.to_owned());
                Ok(CallToolResponse::Complete(required_tool_result(
                    &required, None,
                )))
            }
            Begin::Malformed(required) => Ok(CallToolResponse::Complete(required_tool_result(
                &required, None,
            ))),
            Begin::Refused {
                required,
                settlement,
                ..
            } => Ok(CallToolResponse::Complete(required_tool_result(
                &required,
                settlement.as_ref(),
            ))),
            Begin::Fault(_) | Begin::UnknownRoute => {
                Ok(CallToolResponse::Complete(internal_error_result()))
            }
            Begin::Authorized(authorized) => {
                authorized_tool_call(
                    &self.inner,
                    &self.server,
                    &binding,
                    authorized,
                    request,
                    context,
                )
                .await
            }
            Begin::Settled(settled) => {
                settled_tool_call(&self.inner, settled, request, context).await
            }
        }
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.list_tools(request, context)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.inner.get_tool(name)
    }

    fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CustomResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.on_custom_request(request, context)
    }

    fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.inner.on_cancelled(notification, context)
    }

    fn on_progress(
        &self,
        notification: ProgressNotificationParam,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.inner.on_progress(notification, context)
    }

    fn on_initialized(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.inner.on_initialized(context)
    }

    fn on_roots_list_changed(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.inner.on_roots_list_changed(context)
    }

    fn on_custom_notification(
        &self,
        notification: CustomNotification,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.inner.on_custom_notification(notification, context)
    }

    fn get_info(&self) -> ServerConfig {
        self.inner.get_info()
    }

    fn get_task(
        &self,
        request: GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetTaskResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.get_task(request, context)
    }

    fn update_task(
        &self,
        request: UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.update_task(request, context)
    }

    fn cancel_task(
        &self,
        request: CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        self.inner.cancel_task(request, context)
    }

    fn list_skills(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListSkillsResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.list_skills(request, context)
    }

    fn get_skill(
        &self,
        request: GetSkillRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetSkillResult, McpError>> + MaybeSendFuture + '_ {
        self.inner.get_skill(request, context)
    }

    fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceDirectoryResult, McpError>> + MaybeSendFuture + '_
    {
        self.inner.read_resource_directory(request, context)
    }
}
