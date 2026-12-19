//! The transport-free resource-server engine.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{AsErrorCode, ErrorCode, Fault, FaultKind};
use r402_core::flow::{AcceptedMismatch, FlowError, PaymentFlow, check_accepted, resolve_flow};
use r402_core::limits::MAX_ACCEPTS;
use r402_core::mechanism::{AmountRule, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::settlement::ClaimantKey;
use r402_core::time::{Clock, Sleeper};
use r402_core::version::X402Version;
use r402_core::wire::{
    Extensions, Object, PaymentPayload, PaymentRequest, PaymentRequired, PaymentRequirements,
    ResourceInfo, ResourceInfoError, SettleResponse, SupportedResponse, VerifyResponse,
};

use crate::cache::{Snapshot, SupportedCache};

/// The randomness claimant keys are drawn from: 128 bits per paid request.
///
/// The engine has no generator of its own; the transport injects one
/// (`r402-http`'s `runtime::SystemRandom`).
pub trait Randomness: Send + Sync {
    /// Sixteen bytes from a cryptographically secure source.
    ///
    /// # Errors
    ///
    /// A [`Fault`] of kind [`FaultKind::Randomness`] when the source failed.
    fn random_128(&self) -> Result<[u8; 16], Fault>;
}

/// The facilitator access a resource server needs.
pub trait FacilitatorPort: Send + Sync {
    /// Verifies one payment.
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>>;

    /// Settles one payment under `claimant`.
    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>>;

    /// Fetches the facilitator's supported kinds.
    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>>;
}

/// One acceptable payment offered by a route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// Payment scheme.
    pub scheme: Scheme,
    /// CAIP-2 network.
    pub network: Network,
    /// Seller price.
    pub price: Price,
    /// Recipient.
    pub pay_to: String,
    /// Payment validity budget in seconds.
    pub max_timeout_seconds: u64,
    /// Scheme-specific requirement data.
    pub extra: Option<Object>,
}

/// A priced resource route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Resource metadata.
    pub resource: ResourceInfo,
    /// Acceptable payment offers.
    pub offers: Vec<Offer>,
    /// Extension declarations.
    pub extensions: Option<Extensions>,
    /// Whether the resource response streams.
    pub streaming: bool,
}

/// `/supported` cache timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// How long a value is fresh.
    pub ttl: Duration,
    /// How long a stale value remains usable.
    pub max_stale: Duration,
    /// How long a caller without a usable value waits for a refresh.
    pub wait: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(300),
            max_stale: Duration::from_secs(3600),
            wait: Duration::from_secs(10),
        }
    }
}

/// Resource-server configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    /// `/supported` cache timing.
    pub cache: CacheConfig,
    /// Delay before the single settlement reconciliation retry.
    pub reconcile_delay: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl ServerConfig {
    const DEFAULT: Self = Self {
        cache: CacheConfig {
            ttl: Duration::from_secs(300),
            max_stale: Duration::from_secs(3600),
            wait: Duration::from_secs(10),
        },
        reconcile_delay: Duration::from_secs(2),
    };
}

/// Why a resource server cannot be built.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// A route resource breaks the display rules.
    #[error("route {route}: invalid resource: {source}")]
    InvalidResource {
        /// The route id.
        route: String,
        /// The validation failure.
        source: ResourceInfoError,
    },
    /// A route has no offers.
    #[error("route {route}: offers must not be empty")]
    EmptyOffers {
        /// The route id.
        route: String,
    },
    /// A route has too many offers.
    #[error("route {route}: more than {max} offers")]
    TooManyOffers {
        /// The route id.
        route: String,
        /// The protocol maximum.
        max: usize,
    },
    /// An offer uses a scheme with no registered mechanism.
    #[error("route {route}: scheme {scheme} is not registered")]
    UnregisteredScheme {
        /// The route id.
        route: String,
        /// The unregistered scheme.
        scheme: Scheme,
    },
    /// A price cannot be represented by the mechanism.
    #[error("route {route}: invalid price for {scheme}: {source}")]
    InvalidPrice {
        /// The route id.
        route: String,
        /// The offer scheme.
        scheme: Scheme,
        /// The conversion failure.
        source: PriceError,
    },
    /// Requirements do not resolve to a declared flow.
    #[error("route {route}: invalid flow for {scheme}: {source}")]
    InvalidFlow {
        /// The route id.
        route: String,
        /// The offer scheme.
        scheme: Scheme,
        /// The resolution failure.
        source: FlowError,
    },
    /// Escrow is not part of this stage.
    #[error("route {route}: escrow is stage 3")]
    EscrowUnsupported {
        /// The route id.
        route: String,
        /// The offer scheme.
        scheme: Scheme,
    },
    /// A streaming route has a non-upfront offer.
    #[error("route {route}: streaming requires every offer to be upfront")]
    StreamingRequiresUpfront {
        /// The route id.
        route: String,
    },
    /// An extension declaration is malformed.
    #[error("route {route}: every extension declaration needs object info and schema")]
    InvalidExtensions {
        /// The route id.
        route: String,
    },
    /// The route id was registered twice.
    #[error("duplicate route {route}")]
    DuplicateRoute {
        /// The route id.
        route: String,
    },
    /// Two server mechanisms use the same scheme.
    #[error("duplicate mechanism for scheme {scheme}")]
    DuplicateMechanism {
        /// The duplicated scheme.
        scheme: Scheme,
    },
}

/// The payment presented with one resource request.
#[allow(
    clippy::large_enum_variant,
    reason = "the wire-shaped payload is the common case and the design fixes the shape"
)]
#[derive(Debug)]
pub enum Presented {
    /// No payment was presented.
    Missing,
    /// A decoded payment payload.
    Payload(PaymentPayload),
    /// Payment bytes that failed to decode, identified by their wire error code.
    Malformed(ErrorCode),
}

/// The start of a resource request.
#[allow(
    clippy::large_enum_variant,
    reason = "authorization carries the at-most-once settlement state by value"
)]
#[derive(Debug)]
pub enum Begin {
    /// Payment is required.
    Required(PaymentRequired),
    /// The presented payment was malformed.
    Malformed(PaymentRequired),
    /// The payment was refused.
    Refused {
        /// The current payment requirements, carrying the failure code.
        required: PaymentRequired,
        /// The wire refusal code.
        code: String,
        /// The buyer-facing settlement, when settlement ran.
        settlement: Option<SettleResponse>,
    },
    /// An authorization payment verified; the resource may run.
    Authorized(Authorized),
    /// An upfront payment settled; the resource may run.
    Settled(Settled),
    /// Infrastructure failed.
    Fault(Fault),
    /// The route is unknown.
    UnknownRoute,
}

/// Why a settle-time amount was refused before any facilitator call.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettleAmountError {
    /// The matched mechanism charges exactly the requirements amount.
    #[error("a settle-time amount is valid only for an upto mechanism")]
    NotUpTo,
    /// The requested amount exceeds the authorized maximum.
    #[error("settle amount {requested} exceeds the maximum {maximum}")]
    AboveMaximum {
        /// The authorized maximum.
        maximum: Amount,
        /// The requested settle amount.
        requested: Amount,
    },
}

/// An authorized payment whose settlement can run at most once.
pub struct Authorized {
    server: ResourceServer,
    request: PaymentRequest,
    requirements: PaymentRequirements,
    claimant: ClaimantKey,
    amount_rule: AmountRule,
}

impl std::fmt::Debug for Authorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authorized")
            .field("scheme", &self.requirements.scheme)
            .field("network", &self.requirements.network)
            .finish_non_exhaustive()
    }
}

impl Authorized {
    /// Settles the authorized payment once.
    ///
    /// `None` settles the matched requirements unchanged (their amount is
    /// the maximum for an upto mechanism). `Some(amount)` is valid only for
    /// a mechanism whose [`AmountRule`] is [`AmountRule::UpTo`] and only up
    /// to that maximum; then the settle request carries `amount` in its
    /// requirements while the payload and its `accepted` echo remain
    /// unchanged. The reconciliation retry reuses the same request.
    ///
    /// # Errors
    ///
    /// A [`SettleAmountError`] before any facilitator call when the rule or
    /// maximum forbids `amount`.
    pub async fn settle(mut self, amount: Option<Amount>) -> Result<Settlement, SettleAmountError> {
        if let Some(amount) = amount {
            if self.amount_rule != AmountRule::UpTo {
                return Err(SettleAmountError::NotUpTo);
            }
            let maximum = self.requirements.amount.clone();
            if !amount_at_most(&amount, &maximum) {
                return Err(SettleAmountError::AboveMaximum {
                    maximum,
                    requested: amount,
                });
            }
            self.request.payment_requirements.amount = amount;
        }
        Ok(self.server.settle_rule(&self.request, &self.claimant).await)
    }

    /// Abandons the authorization without settling.
    #[allow(
        clippy::unused_self,
        reason = "consuming self is the no-settlement guarantee"
    )]
    pub fn abandon(self) {}

    /// The requirements the server matched.
    #[must_use]
    pub const fn requirements(&self) -> &PaymentRequirements {
        &self.requirements
    }
}

/// A settled payment receipt.
#[derive(Clone, PartialEq, Eq)]
pub struct Settled {
    receipt: SettleResponse,
}

impl std::fmt::Debug for Settled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settled")
            .field("network", &self.receipt.network)
            .field("success", &self.receipt.success)
            .finish_non_exhaustive()
    }
}

impl Settled {
    /// The buyer-facing receipt.
    #[must_use]
    pub const fn receipt(&self) -> &SettleResponse {
        &self.receipt
    }
}

/// The outcome of settling an authorized payment.
#[derive(Debug)]
pub enum Settlement {
    /// Settlement succeeded.
    Settled(SettleResponse),
    /// Settlement was refused.
    Refused(SettleResponse),
    /// Confirmation remains pending.
    Pending(SettleResponse),
    /// Infrastructure failed.
    Fault(Fault),
}

struct PreparedOffer {
    mechanism: Arc<dyn ServerMechanism>,
    draft: PaymentRequirements,
    flow: PaymentFlow,
}

struct PreparedRoute {
    route: Route,
    offers: Vec<PreparedOffer>,
    memo: Mutex<Option<(u64, BuiltRequired)>>,
}

#[derive(Clone)]
struct BuiltRequired {
    required: PaymentRequired,
    flows: Vec<PaymentFlow>,
    amount_rules: Vec<AmountRule>,
}

impl std::fmt::Debug for PreparedRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRoute").finish_non_exhaustive()
    }
}

struct Inner {
    port: Arc<dyn FacilitatorPort>,
    sleeper: Arc<dyn Sleeper>,
    randomness: Arc<dyn Randomness>,
    config: ServerConfig,
    cache: SupportedCache,
    routes: BTreeMap<String, PreparedRoute>,
}

/// An x402 resource server with an immutable route and mechanism table.
#[derive(Clone)]
pub struct ResourceServer {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ResourceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceServer")
            .field("routes", &self.inner.routes.len())
            .finish_non_exhaustive()
    }
}

impl ResourceServer {
    /// Starts building a resource server.
    #[must_use]
    pub fn builder(
        port: Arc<dyn FacilitatorPort>,
        clock: Arc<dyn Clock>,
        sleeper: Arc<dyn Sleeper>,
        randomness: Arc<dyn Randomness>,
    ) -> ResourceServerBuilder {
        ResourceServerBuilder::new(port, clock, sleeper, randomness)
    }

    /// Returns the current payment requirements of `route`.
    ///
    /// # Errors
    ///
    /// A [`Fault`] when the supported cache cannot produce a usable value,
    /// the route is unknown, or none of the route's offers is supported.
    pub async fn payment_required(&self, route: &str) -> Result<PaymentRequired, Fault> {
        let Some(prepared) = self.inner.routes.get(route) else {
            return Err(Fault::new(FaultKind::Network, "unknown route"));
        };
        let snapshot = self.inner.cache.get().await?;
        Ok(Self::required_for(prepared, &snapshot)?.required)
    }

    /// Starts one resource request.
    pub async fn begin(&self, route: &str, presented: Presented) -> Begin {
        let Some(prepared) = self.inner.routes.get(route) else {
            return Begin::UnknownRoute;
        };
        let snapshot = match self.inner.cache.get().await {
            Ok(snapshot) => snapshot,
            Err(fault) => return Begin::Fault(fault),
        };
        let built = match Self::required_for(prepared, &snapshot) {
            Ok(required) => required,
            Err(fault) => return Begin::Fault(fault),
        };
        let base = built.required.clone();
        match presented {
            Presented::Missing => {
                Begin::Required(with_error(base, "PAYMENT-SIGNATURE header is required"))
            }
            Presented::Malformed(code) => Begin::Malformed(with_error(base, code.as_str())),
            Presented::Payload(payload) => self.begin_payload(built, base, payload).await,
        }
    }

    /// Marks the cached `/supported` value stale.
    pub fn invalidate(&self) {
        self.inner.cache.invalidate();
    }

    async fn begin_payload(
        &self,
        built: BuiltRequired,
        base: PaymentRequired,
        payload: PaymentPayload,
    ) -> Begin {
        let Some(index) = match_requirements(&base.accepts, &payload) else {
            let (_, code) = best_mismatch(&base.accepts, &payload);
            return Begin::Refused {
                required: with_error(base, &code),
                code,
                settlement: None,
            };
        };
        let requirements = base.accepts.get(index).cloned();
        let Some(requirements) = requirements else {
            return Begin::Fault(Fault::bare(FaultKind::Network));
        };
        let flow = built.flows.get(index).copied();
        let amount_rule = built.amount_rules.get(index).copied();
        let request = PaymentRequest {
            x402_version: X402Version,
            payment_payload: payload,
            payment_requirements: requirements.clone(),
        };
        let claimant = match self.claimant_key() {
            Ok(claimant) => claimant,
            Err(fault) => return Begin::Fault(fault),
        };
        match (flow, amount_rule) {
            (Some(PaymentFlow::Authorization), Some(amount_rule)) => {
                self.begin_authorized(base, request, requirements, claimant, amount_rule)
                    .await
            }
            (Some(PaymentFlow::Upfront), _) => self.begin_upfront(base, request, claimant).await,
            _ => Begin::Fault(Fault::bare(FaultKind::Network)),
        }
    }

    fn claimant_key(&self) -> Result<ClaimantKey, Fault> {
        let bytes = self.inner.randomness.random_128()?;
        let mut encoded = String::with_capacity(32);
        for byte in bytes {
            encoded.push(hex_digit(byte >> 4));
            encoded.push(hex_digit(byte & 0x0f));
        }
        ClaimantKey::new(encoded).map_err(|_| Fault::bare(FaultKind::Randomness))
    }

    async fn begin_authorized(
        &self,
        base: PaymentRequired,
        request: PaymentRequest,
        requirements: PaymentRequirements,
        claimant: ClaimantKey,
        amount_rule: AmountRule,
    ) -> Begin {
        match self.inner.port.verify(&request).await {
            Ok(response) => {
                self.invalidate_if_required(response.invalid_reason.as_deref());
                if response.is_valid {
                    Begin::Authorized(Authorized {
                        server: self.clone(),
                        request,
                        requirements,
                        claimant,
                        amount_rule,
                    })
                } else {
                    let code = response
                        .invalid_reason
                        .unwrap_or_else(|| ErrorCode::UnexpectedVerifyError.as_str().to_owned());
                    Begin::Refused {
                        required: with_error(base, &code),
                        code,
                        settlement: None,
                    }
                }
            }
            Err(fault) => Begin::Fault(fault),
        }
    }

    async fn begin_upfront(
        &self,
        base: PaymentRequired,
        request: PaymentRequest,
        claimant: ClaimantKey,
    ) -> Begin {
        match self.settle_rule(&request, &claimant).await {
            Settlement::Settled(receipt) => Begin::Settled(Settled { receipt }),
            Settlement::Refused(settlement) | Settlement::Pending(settlement) => {
                let code = settlement
                    .error_reason
                    .clone()
                    .unwrap_or_else(|| ErrorCode::UnexpectedSettleError.as_str().to_owned());
                Begin::Refused {
                    required: with_error(base, &code),
                    code,
                    settlement: Some(settlement),
                }
            }
            Settlement::Fault(fault) => Begin::Fault(fault),
        }
    }

    async fn settle_rule(&self, request: &PaymentRequest, claimant: &ClaimantKey) -> Settlement {
        let first = self.inner.port.settle(request, claimant).await;
        let reconcile = first.as_ref().map_or(true, |response| {
            response.error_reason.as_deref() == Some(ErrorCode::SettlementPending.as_str())
        });
        let result = if reconcile {
            self.inner
                .sleeper
                .sleep(self.inner.config.reconcile_delay)
                .await;
            self.inner.port.settle(request, claimant).await
        } else {
            first
        };
        self.map_settlement(result)
    }

    fn map_settlement(&self, result: Result<SettleResponse, Fault>) -> Settlement {
        match result {
            Err(fault) => Settlement::Fault(fault),
            Ok(response) => {
                self.invalidate_if_required(response.error_reason.as_deref());
                let response = buyer_response(response);
                if response.success {
                    Settlement::Settled(response)
                } else if response.error_reason.as_deref()
                    == Some(ErrorCode::SettlementPending.as_str())
                {
                    Settlement::Pending(response)
                } else {
                    Settlement::Refused(response)
                }
            }
        }
    }

    fn invalidate_if_required(&self, code: Option<&str>) {
        if code == Some(ErrorCode::InvalidPaymentRequirements.as_str()) {
            self.invalidate();
        }
    }

    fn required_for(route: &PreparedRoute, snapshot: &Snapshot) -> Result<BuiltRequired, Fault> {
        if let Some(required) = memo_required(route, snapshot.generation) {
            return Ok(required);
        }
        let mut accepts = Vec::new();
        let mut flows = Vec::new();
        let mut amount_rules = Vec::new();
        for offer in &route.offers {
            let Some(kind) = snapshot.value.kinds.iter().find(|kind| {
                kind.scheme == offer.draft.scheme && kind.network == offer.draft.network
            }) else {
                continue;
            };
            if let Ok(requirements) = offer
                .mechanism
                .finish_requirements(offer.draft.clone(), kind)
            {
                accepts.push(requirements);
                flows.push(offer.flow);
                amount_rules.push(offer.mechanism.amount_rule());
            }
        }
        if accepts.is_empty() {
            return Err(Fault::new(
                FaultKind::Network,
                "facilitator supports none of the route's offers",
            ));
        }
        let built = BuiltRequired {
            required: PaymentRequired {
                x402_version: X402Version,
                error: None,
                resource: route.route.resource.clone(),
                accepts,
                extensions: route.route.extensions.clone(),
            },
            flows,
            amount_rules,
        };
        store_required(route, snapshot.generation, &built);
        Ok(built)
    }
}

fn hex_digit(value: u8) -> char {
    if value < 10 {
        char::from(b'0' + value)
    } else {
        char::from(b'a' + value - 10)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn memo_required(route: &PreparedRoute, generation: u64) -> Option<BuiltRequired> {
    lock(&route.memo)
        .as_ref()
        .filter(|(memo_generation, _)| *memo_generation == generation)
        .map(|(_, required)| required.clone())
}

fn store_required(route: &PreparedRoute, generation: u64, required: &BuiltRequired) {
    *lock(&route.memo) = Some((generation, required.clone()));
}

fn with_error(mut required: PaymentRequired, error: &str) -> PaymentRequired {
    required.error = Some(error.to_owned());
    required
}

fn normalized(amount: &Amount) -> &str {
    let digits = amount.as_str().trim_start_matches('0');
    if digits.is_empty() { "0" } else { digits }
}

fn amount_at_most(requested: &Amount, maximum: &Amount) -> bool {
    let (requested, maximum) = (normalized(requested), normalized(maximum));
    requested.len() < maximum.len() || (requested.len() == maximum.len() && requested <= maximum)
}

fn buyer_response(mut response: SettleResponse) -> SettleResponse {
    response.error_message = None;
    response
}

const fn mismatch_rank(mismatch: AcceptedMismatch) -> usize {
    match mismatch {
        AcceptedMismatch::Scheme => 0,
        AcceptedMismatch::Network => 1,
        AcceptedMismatch::Asset => 2,
        AcceptedMismatch::PayTo => 3,
        AcceptedMismatch::Amount => 4,
        AcceptedMismatch::AssetTransferMethod => 5,
        AcceptedMismatch::PaymentFlow => 6,
    }
}

fn match_requirements(accepts: &[PaymentRequirements], payload: &PaymentPayload) -> Option<usize> {
    accepts
        .iter()
        .enumerate()
        .find_map(|(index, requirements)| {
            check_accepted(&payload.accepted, requirements)
                .is_ok()
                .then_some(index)
        })
}

fn best_mismatch(
    accepts: &[PaymentRequirements],
    payload: &PaymentPayload,
) -> (AcceptedMismatch, String) {
    let mut best: Option<(usize, AcceptedMismatch)> = None;
    for requirements in accepts {
        if let Err(mismatch) = check_accepted(&payload.accepted, requirements) {
            let rank = mismatch_rank(mismatch);
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, mismatch));
            }
        }
    }
    let mismatch = best.map_or(AcceptedMismatch::Scheme, |(_, mismatch)| mismatch);
    (mismatch, mismatch.error_code().to_owned())
}

/// Builds an immutable resource-server route table.
pub struct ResourceServerBuilder {
    port: Arc<dyn FacilitatorPort>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    randomness: Arc<dyn Randomness>,
    config: ServerConfig,
    mechanisms: BTreeMap<Scheme, Arc<dyn ServerMechanism>>,
    duplicate_mechanism: Option<Scheme>,
    routes: BTreeMap<String, Route>,
    duplicate_route: Option<String>,
}

impl std::fmt::Debug for ResourceServerBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceServerBuilder")
            .field("routes", &self.routes.len())
            .finish_non_exhaustive()
    }
}

impl ResourceServerBuilder {
    fn new(
        port: Arc<dyn FacilitatorPort>,
        clock: Arc<dyn Clock>,
        sleeper: Arc<dyn Sleeper>,
        randomness: Arc<dyn Randomness>,
    ) -> Self {
        Self {
            port,
            clock,
            sleeper,
            randomness,
            config: ServerConfig::default(),
            mechanisms: BTreeMap::new(),
            duplicate_mechanism: None,
            routes: BTreeMap::new(),
            duplicate_route: None,
        }
    }

    /// Replaces the configuration.
    #[must_use]
    pub const fn config(mut self, config: ServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Registers a server mechanism.
    #[must_use]
    pub fn mechanism(mut self, mechanism: Arc<dyn ServerMechanism>) -> Self {
        let scheme = mechanism.scheme().clone();
        if self.mechanisms.insert(scheme.clone(), mechanism).is_some() {
            self.duplicate_mechanism = Some(scheme);
        }
        self
    }

    /// Registers one route under `id`.
    #[must_use]
    pub fn route(mut self, id: impl Into<String>, route: Route) -> Self {
        let id = id.into();
        if self.routes.insert(id.clone(), route).is_some() {
            self.duplicate_route = Some(id);
        }
        self
    }

    /// Builds the server.
    ///
    /// # Errors
    ///
    /// A typed [`BuildError`] describing the first invalid route,
    /// mechanism or offer.
    pub fn build(self) -> Result<ResourceServer, BuildError> {
        if let Some(scheme) = self.duplicate_mechanism {
            return Err(BuildError::DuplicateMechanism { scheme });
        }
        if let Some(route) = self.duplicate_route {
            return Err(BuildError::DuplicateRoute { route });
        }
        let mut routes = BTreeMap::new();
        for (id, route) in self.routes.clone() {
            let prepared = self.prepare_route(&id, route)?;
            routes.insert(id, prepared);
        }
        let cache = SupportedCache::new(
            Arc::clone(&self.port),
            Arc::clone(&self.clock),
            Arc::clone(&self.sleeper),
            self.config.cache,
        );
        Ok(ResourceServer {
            inner: Arc::new(Inner {
                port: self.port,
                sleeper: self.sleeper,
                randomness: self.randomness,
                config: self.config,
                cache,
                routes,
            }),
        })
    }

    fn prepare_route(&self, id: &str, route: Route) -> Result<PreparedRoute, BuildError> {
        validate_route(id, &route)?;
        let mut offers = Vec::new();
        let mut all_upfront = true;
        for offer in &route.offers {
            let mechanism = self.mechanisms.get(&offer.scheme).ok_or_else(|| {
                BuildError::UnregisteredScheme {
                    route: id.to_owned(),
                    scheme: offer.scheme.clone(),
                }
            })?;
            let asset = mechanism
                .parse_price(&offer.price, &offer.network)
                .map_err(|source| BuildError::InvalidPrice {
                    route: id.to_owned(),
                    scheme: offer.scheme.clone(),
                    source,
                })?;
            let mut draft = PaymentRequirements {
                scheme: offer.scheme.clone(),
                network: offer.network.clone(),
                amount: asset.amount,
                asset: asset.asset,
                pay_to: offer.pay_to.clone(),
                max_timeout_seconds: offer.max_timeout_seconds,
                extra: offer.extra.clone(),
            };
            let resolved = resolve_flow(&draft, mechanism.flows()).map_err(|source| {
                BuildError::InvalidFlow {
                    route: id.to_owned(),
                    scheme: offer.scheme.clone(),
                    source,
                }
            })?;
            if resolved.flow == PaymentFlow::Escrow {
                return Err(BuildError::EscrowUnsupported {
                    route: id.to_owned(),
                    scheme: offer.scheme.clone(),
                });
            }
            resolved.apply(&mut draft);
            all_upfront &= resolved.flow == PaymentFlow::Upfront;
            offers.push(PreparedOffer {
                mechanism: Arc::clone(mechanism),
                draft,
                flow: resolved.flow,
            });
        }
        if route.streaming && !all_upfront {
            return Err(BuildError::StreamingRequiresUpfront {
                route: id.to_owned(),
            });
        }
        Ok(PreparedRoute {
            route,
            offers,
            memo: Mutex::new(None),
        })
    }
}

#[allow(
    clippy::redundant_closure_for_method_calls,
    reason = "serde_json is deliberately not a direct dependency of this crate"
)]
fn validate_route(id: &str, route: &Route) -> Result<(), BuildError> {
    route
        .resource
        .validate()
        .map_err(|source| BuildError::InvalidResource {
            route: id.to_owned(),
            source,
        })?;
    if route.offers.is_empty() {
        return Err(BuildError::EmptyOffers {
            route: id.to_owned(),
        });
    }
    if route.offers.len() > MAX_ACCEPTS {
        return Err(BuildError::TooManyOffers {
            route: id.to_owned(),
            max: MAX_ACCEPTS,
        });
    }
    let valid_extensions = route
        .extensions
        .iter()
        .flat_map(|extensions| extensions.0.values())
        .all(|declaration| {
            let info = declaration
                .get("info")
                .is_some_and(|value| value.is_object());
            let schema = declaration
                .get("schema")
                .is_some_and(|value| value.is_object());
            info && schema
        });
    if !valid_extensions {
        return Err(BuildError::InvalidExtensions {
            route: id.to_owned(),
        });
    }
    Ok(())
}
