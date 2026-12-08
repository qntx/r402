//! The transport-free facilitator engine.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::flow::check_accepted;
use r402_core::limits::{MAX_JSON_BYTES, MAX_KINDS};
use r402_core::mechanism::{FacilitatorMechanism, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settle::{Backoff, SettleJob, Spawn, spawn_settle};
use r402_core::settlement::{ClaimantKey, SettlementKey, SettlementLedger};
use r402_core::time::{Clock, Sleeper};
use r402_core::version::X402Version;
use r402_core::wire::{
    Message as _, PaymentRequest, SettleResponse, SupportedKind, SupportedResponse, VerifyResponse,
};

/// The runtime services the engine uses.
#[derive(Clone)]
pub struct Runtime {
    /// The clock.
    pub clock: Arc<dyn Clock>,
    /// The timer.
    pub sleeper: Arc<dyn Sleeper>,
    /// The detached-task runtime.
    pub spawn: Arc<dyn Spawn>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").finish_non_exhaustive()
    }
}

/// Engine limits and timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Deadline budget of one settlement.
    pub settle_timeout: Duration,
    /// Deadline budget of one verification.
    pub verify_timeout: Duration,
    /// Delays between chain observations.
    pub backoff: Backoff,
    /// Most detached settlements running at once.
    pub max_in_flight: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            settle_timeout: Duration::from_secs(20),
            verify_timeout: Duration::from_secs(10),
            backoff: Backoff {
                initial: Duration::from_millis(500),
                max: Duration::from_secs(4),
            },
            max_in_flight: 256,
        }
    }
}

/// Why a facilitator cannot be built.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// The same scheme and network pattern was registered twice.
    #[error("duplicate registration for {scheme} on {network}")]
    Duplicate {
        /// The duplicated scheme.
        scheme: Scheme,
        /// The duplicated network pattern.
        network: NetworkPattern,
    },
    /// No exact-network mechanism was registered.
    #[error("no exact-network mechanism registered")]
    Empty,
    /// `max_in_flight` is zero.
    #[error("max_in_flight must be positive")]
    ZeroLimit,
    /// A timeout is zero.
    #[error("timeouts must be positive")]
    ZeroTimeout,
    /// More than [`MAX_KINDS`] exact-network kinds were registered.
    #[error("too many supported kinds")]
    TooManyKinds,
}

type Registry = BTreeMap<(Scheme, NetworkPattern), Arc<dyn FacilitatorMechanism>>;

/// Builds an immutable facilitator registry.
pub struct FacilitatorBuilder {
    runtime: Runtime,
    ledger: Arc<dyn SettlementLedger>,
    config: Config,
    registry: Registry,
    extensions: BTreeSet<String>,
    observer: Option<Arc<dyn Observer>>,
    duplicate: Option<BuildError>,
}

impl std::fmt::Debug for FacilitatorBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FacilitatorBuilder")
            .field("registrations", &self.registry.len())
            .finish_non_exhaustive()
    }
}

impl FacilitatorBuilder {
    /// A builder using `runtime` and `ledger`.
    #[must_use]
    pub fn new(runtime: Runtime, ledger: Arc<dyn SettlementLedger>) -> Self {
        Self {
            runtime,
            ledger,
            config: Config::default(),
            registry: BTreeMap::new(),
            extensions: BTreeSet::new(),
            observer: None,
            duplicate: None,
        }
    }

    /// Replaces the configuration.
    #[must_use]
    pub const fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    /// Registers `mechanism` for each network pattern.
    #[must_use]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "the binding API consumes the mechanism Arc"
    )]
    pub fn register(
        mut self,
        networks: impl IntoIterator<Item = NetworkPattern>,
        mechanism: Arc<dyn FacilitatorMechanism>,
    ) -> Self {
        for network in networks {
            let key = (mechanism.scheme().clone(), network);
            if self.registry.contains_key(&key) && self.duplicate.is_none() {
                self.duplicate = Some(BuildError::Duplicate {
                    scheme: key.0,
                    network: key.1,
                });
            } else {
                self.registry
                    .entry(key)
                    .or_insert_with(|| Arc::clone(&mechanism));
            }
        }
        self
    }

    /// Lists an extension in `/supported.extensions`; keys are sorted and
    /// duplicate keys are ignored.
    #[must_use]
    pub fn extension(mut self, key: impl Into<String>) -> Self {
        self.extensions.insert(key.into());
        self
    }

    /// Installs the operation observer.
    #[must_use]
    pub fn observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Builds the facilitator.
    ///
    /// # Errors
    ///
    /// A [`BuildError`] for duplicate registrations, no exact-network
    /// registration, zero limits or timeouts, or more than [`MAX_KINDS`]
    /// exact registrations.
    pub fn build(self) -> Result<Facilitator, BuildError> {
        if let Some(error) = self.duplicate {
            return Err(error);
        }
        let exact = self
            .registry
            .keys()
            .filter(|(_, network)| matches!(network, NetworkPattern::Exact(_)))
            .count();
        if exact == 0 {
            return Err(BuildError::Empty);
        }
        if exact > MAX_KINDS {
            return Err(BuildError::TooManyKinds);
        }
        if self.config.max_in_flight == 0 {
            return Err(BuildError::ZeroLimit);
        }
        if self.config.settle_timeout.is_zero() || self.config.verify_timeout.is_zero() {
            return Err(BuildError::ZeroTimeout);
        }
        let fallback_network = self
            .registry
            .iter()
            .find_map(|((_, pattern), _)| match pattern {
                NetworkPattern::Exact(network) => Some(network.clone()),
                NetworkPattern::Namespace(_) => None,
            });
        let Some(fallback_network) = fallback_network else {
            return Err(BuildError::Empty);
        };
        Ok(Facilitator {
            inner: Arc::new(Inner {
                runtime: self.runtime,
                ledger: self.ledger,
                config: self.config,
                registry: self.registry,
                extensions: self.extensions.into_iter().collect(),
                observer: self.observer,
                fallback_network,
                tracker: Arc::new(Mutex::new(Tracker::default())),
                accepting: AtomicBool::new(true),
                verifying: AtomicUsize::new(0),
            }),
        })
    }
}

/// The transport saw more than [`MAX_JSON_BYTES`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, thiserror::Error)]
#[error("request body is too large")]
pub struct TooLarge;

/// HTTP-style status of a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    /// 200.
    Ok,
    /// 400.
    BadRequest,
    /// 403.
    Forbidden,
    /// 413.
    PayloadTooLarge,
    /// 429.
    TooManyRequests,
    /// 500.
    InternalError,
    /// 503.
    ServiceUnavailable,
    /// 504.
    GatewayTimeout,
}

impl Status {
    /// The numeric status code.
    #[must_use]
    pub const fn code(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::BadRequest => 400,
            Self::Forbidden => 403,
            Self::PayloadTooLarge => 413,
            Self::TooManyRequests => 429,
            Self::InternalError => 500,
            Self::ServiceUnavailable => 503,
            Self::GatewayTimeout => 504,
        }
    }
}

/// The operator-facing outcome class of one call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The operation succeeded or was accepted.
    Accepted,
    /// The payment was rejected.
    Rejected,
    /// Settlement confirmation is still pending.
    Pending,
    /// The request body was malformed or too large.
    Malformed,
    /// Infrastructure failed.
    Fault(FaultKind),
    /// The facilitator is overloaded or shutting down.
    Unavailable,
    /// The embedder's admission refused the request.
    Denied,
    /// The caller's future was dropped before the reply: HTTP timeout or
    /// disconnect. A settlement keeps running detached.
    Abandoned,
}

/// Why an embedder refused a decoded request. The reason is a short
/// machine-readable token chosen by the embedder (e.g. `"forbidden_network"`);
/// it is `'static`, so it can never carry request text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denial {
    /// 403: the caller may not use this scheme or network.
    Forbidden(&'static str),
    /// 429: the caller's allowance for this scheme or network is exhausted.
    TooManyRequests(&'static str),
}

impl Denial {
    /// The reply status of the denial.
    #[must_use]
    pub const fn status(self) -> Status {
        match self {
            Self::Forbidden(_) => Status::Forbidden,
            Self::TooManyRequests(_) => Status::TooManyRequests,
        }
    }

    /// The machine-readable reason token.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Forbidden(reason) | Self::TooManyRequests(reason) => reason,
        }
    }
}

/// Operations currently running in the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InFlight {
    /// Verify operations from entry to reply (or drop).
    pub verify: usize,
    /// Settlements holding a slot: from the slot acquisition to the end of
    /// the detached task, whether or not a caller still waits.
    pub settle: usize,
}

/// One response with its transport status and outcome class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply<T> {
    /// The transport status.
    pub status: Status,
    /// The wire response body.
    pub body: T,
    /// The operator-facing outcome.
    pub outcome: Outcome,
}

/// The operation an observer sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// `/verify`.
    Verify,
    /// `/settle`.
    Settle,
    /// `/supported`.
    Supported,
}

/// One finished operation as an observer sees it. Every field is a
/// closed value: the scheme and network are the facilitator's own
/// registration, never text from the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finished<'a> {
    /// The operation.
    pub operation: Operation,
    /// The registered scheme the request named; `None` when the body did
    /// not decode or named a scheme no registration has.
    pub scheme: Option<&'a Scheme>,
    /// The registration serving the request's network (`Exact` or a
    /// `namespace:*` pattern); `None` when the body did not decode or no
    /// registration serves the network.
    pub network: Option<&'a NetworkPattern>,
    /// The outcome.
    pub outcome: Outcome,
    /// How long the operation took at the engine's clock.
    pub duration: Duration,
}

/// A behaviorless observation seam. Every `started` is paired with exactly
/// one `finished`: when the caller drops the operation's future before the
/// reply, the drop reports [`Outcome::Abandoned`].
pub trait Observer: Send + Sync {
    /// An operation started.
    fn started(&self, operation: Operation);
    /// An operation finished.
    fn finished(&self, event: &Finished<'_>);
}

/// The settlements still running when shutdown finished waiting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Keys of still-running settlements, sorted and deduplicated.
    pub pending: Vec<SettlementKey>,
}

struct Inner {
    runtime: Runtime,
    ledger: Arc<dyn SettlementLedger>,
    config: Config,
    registry: Registry,
    extensions: Vec<String>,
    observer: Option<Arc<dyn Observer>>,
    fallback_network: Network,
    tracker: Arc<Mutex<Tracker>>,
    accepting: AtomicBool,
    verifying: AtomicUsize,
}

/// An x402 facilitator with an immutable mechanism registry.
#[derive(Clone)]
pub struct Facilitator {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Facilitator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Facilitator")
            .field("accepting", &self.is_accepting())
            .finish_non_exhaustive()
    }
}

/// The registration the engine resolved for a request so far, by
/// reference into the registry keys.
#[derive(Clone, Copy, Debug, Default)]
struct Resolution<'r> {
    scheme: Option<&'r Scheme>,
    network: Option<&'r NetworkPattern>,
}

/// Pairs one `started` with exactly one `finished`: dropping it reports
/// [`Outcome::Abandoned`] with whatever was resolved so far, and it holds
/// the verify counter of [`InFlight`] for its operation's lifetime.
struct Finish<'r> {
    inner: Arc<Inner>,
    operation: Operation,
    start: r402_core::time::UnixTime,
    resolution: Resolution<'r>,
    done: bool,
}

impl Finish<'_> {
    fn end(&mut self, outcome: Outcome) {
        self.done = true;
        self.report(outcome);
    }

    fn report(&self, outcome: Outcome) {
        if let Some(observer) = &self.inner.observer {
            let duration = self.inner.runtime.clock.now().saturating_since(self.start);
            observer.finished(&Finished {
                operation: self.operation,
                scheme: self.resolution.scheme,
                network: self.resolution.network,
                outcome,
                duration,
            });
        }
    }
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        if matches!(self.operation, Operation::Verify) {
            self.inner.verifying.fetch_sub(1, Ordering::SeqCst);
        }
        if !self.done {
            self.report(Outcome::Abandoned);
        }
    }
}

impl Facilitator {
    /// Handles one serialized `/verify` body.
    ///
    /// `admit` is the embedder's admission hook, called exactly once when
    /// the body decoded and a registration serves the request's network,
    /// before any other check or mechanism or ledger call.
    pub async fn handle_verify(
        &self,
        body: Result<&[u8], TooLarge>,
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
    ) -> Reply<VerifyResponse> {
        let mut finish = self.begin(Operation::Verify);
        let reply = self
            .handle_verify_inner(body, admit, &mut finish.resolution)
            .await;
        finish.end(reply.outcome);
        reply
    }

    /// Handles one serialized `/settle` body.
    ///
    /// `idempotency_keys` are the raw values of every `Idempotency-Key`
    /// header of the request: none means no claimant, exactly one is
    /// decoded, and a malformed or repeated key is a malformed request.
    ///
    /// The engine does not verify first: settlement itself establishes
    /// validity in the mechanism's `prepare` step.
    ///
    /// `admit` is the embedder's admission hook, called exactly once when
    /// the body decoded and a registration serves the request's network,
    /// before the `accepted` check, the slot acquisition and any mechanism
    /// or ledger call.
    pub async fn handle_settle(
        &self,
        body: Result<&[u8], TooLarge>,
        idempotency_keys: &[&[u8]],
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
    ) -> Reply<SettleResponse> {
        let mut finish = self.begin(Operation::Settle);
        let reply = self
            .handle_settle_inner(body, idempotency_keys, admit, &mut finish.resolution)
            .await;
        finish.end(reply.outcome);
        reply
    }

    /// Handles `GET /supported`.
    #[must_use]
    pub fn handle_supported(&self) -> Reply<SupportedResponse> {
        let mut finish = self.begin(Operation::Supported);
        let mut kinds = Vec::new();
        let mut signers: BTreeMap<NetworkPattern, Vec<String>> = BTreeMap::new();
        for ((scheme, pattern), mechanism) in &self.inner.registry {
            let NetworkPattern::Exact(network) = pattern else {
                continue;
            };
            kinds.push(SupportedKind {
                x402_version: X402Version,
                scheme: scheme.clone(),
                network: network.clone(),
                extra: mechanism.kind_extra(network),
            });
            signers
                .entry(mechanism.family().clone())
                .or_default()
                .extend(mechanism.signers(network));
        }
        for addresses in signers.values_mut() {
            addresses.sort();
            addresses.dedup();
        }
        let reply = Reply {
            status: Status::Ok,
            body: SupportedResponse {
                kinds,
                extensions: self.inner.extensions.clone(),
                signers,
            },
            outcome: Outcome::Accepted,
        };
        finish.end(reply.outcome);
        reply
    }

    /// Verifies one decoded payment request. An in-process caller already
    /// holds the decoded request, so no admission hook runs.
    pub async fn verify(&self, request: &PaymentRequest) -> Reply<VerifyResponse> {
        let mut finish = self.begin(Operation::Verify);
        let reply = self
            .verify_inner(request, allow, &mut finish.resolution)
            .await;
        finish.end(reply.outcome);
        reply
    }

    /// Settles one decoded payment request for `claimant`. The returned
    /// future may be dropped; the settlement itself is detached and runs to
    /// completion.
    pub async fn settle(
        &self,
        request: PaymentRequest,
        claimant: Option<ClaimantKey>,
    ) -> Reply<SettleResponse> {
        let mut finish = self.begin(Operation::Settle);
        let reply = self
            .settle_inner(request, claimant, allow, &mut finish.resolution)
            .await;
        finish.end(reply.outcome);
        reply
    }

    /// Stops accepting work and waits for settlements to finish or
    /// `grace` to elapse.
    pub async fn shutdown(&self, grace: Duration) -> ShutdownReport {
        self.inner.accepting.store(false, Ordering::SeqCst);
        let idle = Idle {
            tracker: &self.inner.tracker,
        };
        if matches!(
            race(idle, self.inner.runtime.sleeper.sleep(grace)).await,
            Either::Left(())
        ) {
            return ShutdownReport::default();
        }
        ShutdownReport {
            pending: self.pending_keys(),
        }
    }

    /// The runtime services, used by transports for request timeouts.
    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        &self.inner.runtime
    }

    /// Whether new verify and settle calls are accepted.
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        self.inner.accepting.load(Ordering::SeqCst)
    }

    /// Operations currently running in the engine.
    #[must_use]
    pub fn in_flight(&self) -> InFlight {
        InFlight {
            verify: self.inner.verifying.load(Ordering::SeqCst),
            settle: lock(&self.inner.tracker).entries.len(),
        }
    }

    fn begin(&self, operation: Operation) -> Finish<'_> {
        if let Some(observer) = &self.inner.observer {
            observer.started(operation);
        }
        if matches!(operation, Operation::Verify) {
            self.inner.verifying.fetch_add(1, Ordering::SeqCst);
        }
        Finish {
            inner: Arc::clone(&self.inner),
            operation,
            start: self.inner.runtime.clock.now(),
            resolution: Resolution::default(),
            done: false,
        }
    }

    async fn handle_verify_inner<'s>(
        &'s self,
        body: Result<&[u8], TooLarge>,
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
        resolution: &mut Resolution<'s>,
    ) -> Reply<VerifyResponse> {
        let bytes = match body {
            Err(_) => return malformed_verify(Status::PayloadTooLarge, ErrorCode::InvalidPayload),
            Ok(bytes) if bytes.len() > MAX_JSON_BYTES => {
                return malformed_verify(Status::PayloadTooLarge, ErrorCode::InvalidPayload);
            }
            Ok(bytes) => bytes,
        };
        match PaymentRequest::from_json(bytes) {
            Ok(request) => self.verify_inner(&request, admit, resolution).await,
            Err(error) => {
                let status = match error.code() {
                    ErrorCode::InvalidX402Version => Status::Ok,
                    _ => Status::BadRequest,
                };
                malformed_verify(status, error.code())
            }
        }
    }

    async fn handle_settle_inner<'s>(
        &'s self,
        body: Result<&[u8], TooLarge>,
        idempotency_keys: &[&[u8]],
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
        resolution: &mut Resolution<'s>,
    ) -> Reply<SettleResponse> {
        let bytes = match body {
            Err(_) => {
                return malformed_settle(
                    self.network_hint(None),
                    Status::PayloadTooLarge,
                    ErrorCode::InvalidPayload,
                );
            }
            Ok(bytes) if bytes.len() > MAX_JSON_BYTES => {
                return malformed_settle(
                    self.network_hint(Some(bytes)),
                    Status::PayloadTooLarge,
                    ErrorCode::InvalidPayload,
                );
            }
            Ok(bytes) => bytes,
        };
        let claimant = match idempotency_keys {
            [] => None,
            [value] => match ClaimantKey::from_header(value) {
                Ok(key) => Some(key),
                Err(_) => {
                    return malformed_settle(
                        self.network_hint(Some(bytes)),
                        Status::BadRequest,
                        ErrorCode::InvalidPayload,
                    );
                }
            },
            _ => {
                return malformed_settle(
                    self.network_hint(Some(bytes)),
                    Status::BadRequest,
                    ErrorCode::InvalidPayload,
                );
            }
        };
        match PaymentRequest::from_json(bytes) {
            Ok(request) => {
                self.settle_inner(request, claimant, admit, resolution)
                    .await
            }
            Err(error) => {
                let status = match error.code() {
                    ErrorCode::InvalidX402Version => Status::Ok,
                    _ => Status::BadRequest,
                };
                malformed_settle(self.network_hint(Some(bytes)), status, error.code())
            }
        }
    }

    async fn verify_inner<'s>(
        &'s self,
        request: &PaymentRequest,
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
        resolution: &mut Resolution<'s>,
    ) -> Reply<VerifyResponse> {
        if !self.is_accepting() {
            return verify_unavailable();
        }
        let mechanism = match self.resolve(request, resolution) {
            Ok(mechanism) => mechanism,
            Err(rejection) => return verify_rejection(Status::Ok, &rejection, Outcome::Rejected),
        };
        if let Err(denial) = admit(
            &request.payment_requirements.network,
            &request.payment_requirements.scheme,
        ) {
            return verify_denial(denial);
        }
        if let Err(rejection) = accepted(request, false) {
            return verify_rejection(Status::Ok, &rejection, Outcome::Rejected);
        }
        let ctx = VerifyContext {
            now: self.inner.runtime.clock.now(),
        };
        let verification = mechanism.verify(request, &ctx);
        let timeout = self
            .inner
            .runtime
            .sleeper
            .sleep(self.inner.config.verify_timeout);
        let result = match race(verification, timeout).await {
            Either::Left(result) => result,
            Either::Right(()) => Err(Fault::bare(FaultKind::Timeout)),
        };
        match result {
            Ok(Ok(verified)) => Reply {
                status: Status::Ok,
                body: VerifyResponse {
                    is_valid: true,
                    invalid_reason: None,
                    invalid_message: None,
                    payer: verified.payer,
                    extensions: None,
                    extra: None,
                },
                outcome: Outcome::Accepted,
            },
            Ok(Err(rejection)) => verify_rejection(Status::Ok, &rejection, Outcome::Rejected),
            Err(fault) => {
                let rejection = Rejection::new(&ErrorCode::UnexpectedVerifyError);
                Reply {
                    status: Status::InternalError,
                    body: VerifyResponse::invalid(&rejection),
                    outcome: Outcome::Fault(fault.kind()),
                }
            }
        }
    }

    async fn settle_inner<'s>(
        &'s self,
        request: PaymentRequest,
        claimant: Option<ClaimantKey>,
        admit: impl FnOnce(&Network, &Scheme) -> Result<(), Denial> + Send,
        resolution: &mut Resolution<'s>,
    ) -> Reply<SettleResponse> {
        if !self.is_accepting() {
            return settle_unavailable(
                request.payment_requirements.network.clone(),
                "facilitator is shutting down",
            );
        }
        let mechanism = match self.resolve(&request, resolution) {
            Ok(mechanism) => mechanism,
            Err(rejection) => {
                return settle_rejection(&request, &rejection, Outcome::Rejected);
            }
        };
        if let Err(denial) = admit(
            &request.payment_requirements.network,
            &request.payment_requirements.scheme,
        ) {
            return settle_denial(&request, denial);
        }
        if let Err(rejection) = accepted(&request, true) {
            return settle_rejection(&request, &rejection, Outcome::Rejected);
        }
        let key = mechanism.settlement().key(&request).ok();
        let Some(guard) = self.acquire_slot(key) else {
            return settle_unavailable(
                request.payment_requirements.network.clone(),
                "facilitator overloaded",
            );
        };
        let deadline = self
            .inner
            .runtime
            .clock
            .now()
            .saturating_add(self.inner.config.settle_timeout);
        let network = request.payment_requirements.network.clone();
        let job = SettleJob {
            request,
            claimant,
            mechanism,
            ledger: Arc::clone(&self.inner.ledger),
            clock: Arc::clone(&self.inner.runtime.clock),
            sleeper: Arc::clone(&self.inner.runtime.sleeper),
            deadline,
            backoff: self.inner.config.backoff,
        };
        let spawner = TrackingSpawn {
            inner: Arc::clone(&self.inner.runtime.spawn),
            guard,
        };
        let result = spawn_settle(&spawner, job).await;
        match result {
            Ok(response) => {
                let outcome = if response.success {
                    Outcome::Accepted
                } else if response.error_reason.as_deref()
                    == Some(ErrorCode::SettlementPending.as_str())
                {
                    Outcome::Pending
                } else {
                    Outcome::Rejected
                };
                Reply {
                    status: Status::Ok,
                    body: response,
                    outcome,
                }
            }
            Err(fault) => {
                let rejection = Rejection::new(&ErrorCode::UnexpectedSettleError);
                Reply {
                    status: Status::InternalError,
                    body: SettleResponse::failure(network, &rejection, None),
                    outcome: Outcome::Fault(fault.kind()),
                }
            }
        }
    }

    /// Resolves the serving registration, recording the registered scheme
    /// and network pattern in `resolution` as soon as they are known.
    fn resolve<'s>(
        &'s self,
        request: &PaymentRequest,
        resolution: &mut Resolution<'s>,
    ) -> Result<Arc<dyn FacilitatorMechanism>, Rejection> {
        let scheme = &request.payment_requirements.scheme;
        let network = &request.payment_requirements.network;
        let exact = (scheme.clone(), NetworkPattern::Exact(network.clone()));
        if let Some((key, mechanism)) = self.inner.registry.get_key_value(&exact) {
            resolution.scheme = Some(&key.0);
            resolution.network = Some(&key.1);
            return Ok(Arc::clone(mechanism));
        }
        let Some(known) = self
            .inner
            .registry
            .keys()
            .find(|(registered, _)| registered == scheme)
        else {
            return Err(Rejection::new(&ErrorCode::UnsupportedScheme));
        };
        resolution.scheme = Some(&known.0);
        match self
            .inner
            .registry
            .iter()
            .find(|((registered, pattern), _)| registered == scheme && pattern.matches(network))
        {
            Some((key, mechanism)) => {
                resolution.network = Some(&key.1);
                Ok(Arc::clone(mechanism))
            }
            None => Err(Rejection::new(&ErrorCode::InvalidNetwork)),
        }
    }

    fn acquire_slot(&self, key: Option<SettlementKey>) -> Option<Arc<SlotGuard>> {
        let mut tracker = lock(&self.inner.tracker);
        if tracker.entries.len() >= self.inner.config.max_in_flight {
            return None;
        }
        let id = tracker.next_id;
        tracker.next_id = tracker.next_id.checked_add(1)?;
        tracker.entries.insert(id, key);
        drop(tracker);
        Some(Arc::new(SlotGuard {
            id,
            tracker: Arc::clone(&self.inner.tracker),
        }))
    }

    fn pending_keys(&self) -> Vec<SettlementKey> {
        let mut keys: Vec<_> = lock(&self.inner.tracker)
            .entries
            .values()
            .flatten()
            .cloned()
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    pub(crate) fn network_hint(&self, bytes: Option<&[u8]>) -> Network {
        let parsed =
            bytes.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
        for path in [
            &["paymentRequirements", "network"][..],
            &["paymentPayload", "accepted", "network"][..],
        ] {
            if let Some(network) = parsed
                .as_ref()
                .and_then(|value| path.iter().try_fold(value, |v, key| v.get(*key)))
                .and_then(serde_json::Value::as_str)
                .and_then(|raw| raw.parse::<Network>().ok())
            {
                return network;
            }
        }
        self.inner.fallback_network.clone()
    }
}

fn malformed_verify(status: Status, code: ErrorCode) -> Reply<VerifyResponse> {
    let rejection = Rejection::new(&code);
    Reply {
        status,
        body: VerifyResponse::invalid(&rejection),
        outcome: Outcome::Malformed,
    }
}

fn malformed_settle(network: Network, status: Status, code: ErrorCode) -> Reply<SettleResponse> {
    let rejection = Rejection::new(&code);
    Reply {
        status,
        body: SettleResponse::failure(network, &rejection, None),
        outcome: Outcome::Malformed,
    }
}

fn verify_rejection(
    status: Status,
    rejection: &Rejection,
    outcome: Outcome,
) -> Reply<VerifyResponse> {
    Reply {
        status,
        body: VerifyResponse::invalid(rejection),
        outcome,
    }
}

fn settle_rejection(
    request: &PaymentRequest,
    rejection: &Rejection,
    outcome: Outcome,
) -> Reply<SettleResponse> {
    Reply {
        status: Status::Ok,
        body: SettleResponse::failure(
            request.payment_requirements.network.clone(),
            rejection,
            None,
        ),
        outcome,
    }
}

fn allow(_: &Network, _: &Scheme) -> Result<(), Denial> {
    Ok(())
}

fn verify_denial(denial: Denial) -> Reply<VerifyResponse> {
    let rejection = Rejection::new(&ErrorCode::UnexpectedVerifyError).with_message(denial.reason());
    Reply {
        status: denial.status(),
        body: VerifyResponse::invalid(&rejection),
        outcome: Outcome::Denied,
    }
}

fn settle_denial(request: &PaymentRequest, denial: Denial) -> Reply<SettleResponse> {
    let rejection = Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(denial.reason());
    Reply {
        status: denial.status(),
        body: SettleResponse::failure(
            request.payment_requirements.network.clone(),
            &rejection,
            None,
        ),
        outcome: Outcome::Denied,
    }
}

fn verify_unavailable() -> Reply<VerifyResponse> {
    let rejection = Rejection::new(&ErrorCode::UnexpectedVerifyError)
        .with_message("facilitator is shutting down");
    Reply {
        status: Status::ServiceUnavailable,
        body: VerifyResponse::invalid(&rejection),
        outcome: Outcome::Unavailable,
    }
}

fn settle_unavailable(network: Network, message: &'static str) -> Reply<SettleResponse> {
    let rejection = Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(message);
    Reply {
        status: Status::ServiceUnavailable,
        body: SettleResponse::failure(network, &rejection, None),
        outcome: Outcome::Unavailable,
    }
}

fn accepted(request: &PaymentRequest, settle: bool) -> Result<(), Rejection> {
    let accepted_requirements = &request.payment_payload.accepted;
    let authoritative = &request.payment_requirements;
    let result = if settle {
        let mut without_amount = authoritative.clone();
        without_amount.amount = accepted_requirements.amount.clone();
        check_accepted(accepted_requirements, &without_amount)
    } else {
        check_accepted(accepted_requirements, authoritative)
    };
    result.map_err(|mismatch| Rejection::new(&mismatch))
}

#[derive(Default)]
struct Tracker {
    entries: BTreeMap<u64, Option<SettlementKey>>,
    waiters: Vec<Waker>,
    next_id: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct SlotGuard {
    id: u64,
    tracker: Arc<Mutex<Tracker>>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let wakers = {
            let mut tracker = lock(&self.tracker);
            tracker.entries.remove(&self.id);
            if tracker.entries.is_empty() {
                std::mem::take(&mut tracker.waiters)
            } else {
                Vec::new()
            }
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

struct TrackingSpawn {
    inner: Arc<dyn Spawn>,
    guard: Arc<SlotGuard>,
}

impl Spawn for TrackingSpawn {
    fn spawn(&self, task: r402_core::BoxFuture<'static, ()>) {
        let guard = Arc::clone(&self.guard);
        self.inner.spawn(Box::pin(async move {
            let _guard = guard;
            task.await;
        }));
    }
}

struct Idle<'a> {
    tracker: &'a Mutex<Tracker>,
}

impl Future for Idle<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut tracker = lock(self.tracker);
        if tracker.entries.is_empty() {
            return Poll::Ready(());
        }
        if !tracker
            .waiters
            .iter()
            .any(|waker| waker.will_wake(cx.waker()))
        {
            tracker.waiters.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

pub(crate) enum Either<L, R> {
    Left(L),
    Right(R),
}

pub(crate) async fn race<L: Future, R: Future>(left: L, right: R) -> Either<L::Output, R::Output> {
    let mut left = pin!(left);
    let mut right = pin!(right);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = left.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(value));
        }
        right.as_mut().poll(cx).map(Either::Right)
    })
    .await
}
