//! The transport-free buyer engine.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use r402_core::amount::Amount;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext};
use r402_core::network::Network;
use r402_core::scheme::Scheme;
use r402_core::time::{Clock, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequired, PaymentRequirements};

/// An asset on one network.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AssetKey {
    /// CAIP-2 network.
    pub network: Network,
    /// Asset identifier.
    pub asset: String,
}

/// Fixed-window spending limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Window length.
    pub window: Duration,
    /// Limit per asset.
    pub limits: BTreeMap<AssetKey, Amount>,
    /// Most tracked `(host, asset)` windows.
    pub max_hosts: usize,
}

/// Buyer payment policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// Allowed schemes; absent means every registered scheme.
    pub schemes: Option<BTreeSet<Scheme>>,
    /// Allowed networks; absent means every network.
    pub networks: Option<BTreeSet<Network>>,
    /// Allowed assets; absent means every asset.
    pub assets: Option<BTreeSet<AssetKey>>,
    /// Per-asset maximum for one payment.
    pub max_amount: BTreeMap<AssetKey, Amount>,
    /// Optional fixed-window budget.
    pub budget: Option<Budget>,
}

/// Why a client cannot be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// No client mechanism was registered.
    Empty,
    /// Two mechanisms of the same type use the same scheme.
    Duplicate {
        /// The duplicated scheme.
        scheme: Scheme,
    },
    /// The budget window is zero.
    ZeroWindow,
    /// The budget host limit is zero.
    ZeroHostLimit,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("no client mechanism registered"),
            Self::Duplicate { scheme } => {
                write!(f, "duplicate mechanism type for scheme {scheme}")
            }
            Self::ZeroWindow => f.write_str("budget window must be positive"),
            Self::ZeroHostLimit => f.write_str("budget max_hosts must be positive"),
        }
    }
}

impl std::error::Error for BuildError {}

/// Why one `accepts` entry cannot be paid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The flow is unknown to this implementation.
    UnknownFlow,
    /// No mechanism is registered for the scheme.
    UnregisteredScheme,
    /// No registered mechanism of the scheme supports the requirements.
    Unsupported,
    /// Policy does not allow the scheme.
    SchemeNotAllowed,
    /// Policy does not allow the network.
    NetworkNotAllowed,
    /// Policy does not allow the asset.
    AssetNotAllowed,
    /// The amount exceeds the per-payment maximum.
    AboveMaximum,
    /// The amount does not parse as `u128`.
    BadAmount,
    /// The fixed-window budget is exhausted.
    BudgetExhausted,
}

/// Why no payment could be built.
#[derive(Debug)]
pub enum PayError {
    /// Every `accepts` entry was refused, in server order.
    NothingAcceptable(Vec<Refusal>),
    /// The bounded budget map is full.
    TooManyHosts,
    /// The selected mechanism failed.
    Mechanism(CreatePayloadError),
}

impl fmt::Display for PayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingAcceptable(refusals) => {
                write!(f, "no acceptable payment requirements ({refusals:?})")
            }
            Self::TooManyHosts => f.write_str("too many budgeted hosts"),
            Self::Mechanism(error) => write!(f, "mechanism failed: {error}"),
        }
    }
}

impl std::error::Error for PayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Mechanism(error) => Some(error),
            Self::NothingAcceptable(_) | Self::TooManyHosts => None,
        }
    }
}

#[derive(Debug)]
struct Window {
    start: UnixTime,
    spent: u128,
    generation: u64,
}

type Windows = BTreeMap<(String, AssetKey), Window>;

#[derive(Debug)]
struct Reservation {
    windows: Arc<Mutex<Windows>>,
    host: String,
    key: AssetKey,
    amount: u128,
    generation: u64,
}

#[derive(Debug)]
struct ReservationGuard(Option<Reservation>);

impl ReservationGuard {
    fn defuse(mut self) -> Option<Reservation> {
        self.0.take()
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if let Some(reservation) = self.0.take() {
            reservation.release();
        }
    }
}

impl Reservation {
    fn release(self) {
        let mut windows = lock(&self.windows);
        if let Some(window) = windows.get_mut(&(self.host, self.key))
            && window.generation == self.generation
        {
            window.spent = window.spent.saturating_sub(self.amount);
        }
    }
}

/// A built payment and its budget reservation.
pub struct Payment {
    /// The assembled payment payload.
    pub payload: PaymentPayload,
    /// The selected requirements.
    pub requirements: PaymentRequirements,
    reservation: Option<Reservation>,
}

impl fmt::Debug for Payment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payment")
            .field("scheme", &self.requirements.scheme)
            .field("network", &self.requirements.network)
            .finish_non_exhaustive()
    }
}

impl Payment {
    /// Releases the reserved budget.
    pub fn release(self) {
        if let Some(reservation) = self.reservation {
            reservation.release();
        }
    }

    /// Consumes the payment and keeps the budget committed.
    #[must_use]
    pub fn into_payload(self) -> PaymentPayload {
        self.payload
    }
}

struct Inner {
    clock: Arc<dyn Clock>,
    mechanisms: BTreeMap<Scheme, Vec<Arc<dyn ClientMechanism>>>,
    policy: Policy,
    windows: Arc<Mutex<Windows>>,
}

/// An x402 buyer client with an immutable mechanism table and policy.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("mechanisms", &self.inner.mechanisms.len())
            .finish_non_exhaustive()
    }
}

#[allow(
    variant_size_differences,
    reason = "private per-entry evaluation keeps the parsed amount"
)]
enum Evaluation {
    Acceptable {
        flow: PaymentFlow,
        amount: u128,
        mechanism: Arc<dyn ClientMechanism>,
    },
    Refused(Refusal),
}

enum Reserved {
    Yes(Option<Reservation>),
    Exhausted,
    TooManyHosts,
}

impl Client {
    /// Starts building a client.
    #[must_use]
    pub fn builder(clock: Arc<dyn Clock>) -> ClientBuilder {
        ClientBuilder::new(clock)
    }

    /// Pays the best acceptable entry of `required` for `host`.
    ///
    /// # Errors
    ///
    /// A [`PayError`] when every entry is refused, the bounded budget map
    /// is full, or the selected mechanism cannot create the payload.
    pub async fn pay(&self, host: &str, required: &PaymentRequired) -> Result<Payment, PayError> {
        let mut outcomes = Vec::new();
        for (index, requirements) in required.accepts.iter().enumerate() {
            outcomes.push((index, self.evaluate(requirements)));
        }
        let mut candidates: Vec<(usize, PaymentFlow)> = outcomes
            .iter()
            .filter_map(|(index, evaluation)| match evaluation {
                Evaluation::Acceptable { flow, .. } => Some((*index, *flow)),
                Evaluation::Refused(_) => None,
            })
            .collect();
        candidates.sort_by_key(|(index, flow)| (flow_rank(*flow), *index));
        if candidates.is_empty() {
            return Err(PayError::NothingAcceptable(refusals(&outcomes)));
        }
        for (index, _) in candidates {
            let Some(requirements) = required.accepts.get(index) else {
                continue;
            };
            let key = asset_key(requirements);
            let (amount, mechanism) = match outcomes.get(index).map(|(_, evaluation)| evaluation) {
                Some(Evaluation::Acceptable {
                    amount, mechanism, ..
                }) => (*amount, Arc::clone(mechanism)),
                _ => continue,
            };
            let reserved = self.reserve(host, &key, amount);
            let reservation = match reserved {
                Reserved::Yes(reservation) => ReservationGuard(reservation),
                Reserved::Exhausted => continue,
                Reserved::TooManyHosts => return Err(PayError::TooManyHosts),
            };
            let ctx = PayloadContext {
                now: self.inner.clock.now(),
                extensions: required.extensions.as_ref(),
            };
            let created = mechanism.create_payload(requirements, &ctx).await;
            match created {
                Ok(scheme_payload) => {
                    return Ok(Payment {
                        payload: PaymentPayload {
                            x402_version: X402Version,
                            resource: Some(required.resource.clone()),
                            accepted: requirements.clone(),
                            payload: scheme_payload.payload,
                            extensions: required.extensions.clone(),
                        },
                        requirements: requirements.clone(),
                        reservation: reservation.defuse(),
                    });
                }
                Err(error) => {
                    drop(reservation);
                    return Err(PayError::Mechanism(error));
                }
            }
        }
        Err(PayError::NothingAcceptable(budget_refusals(&outcomes)))
    }

    fn evaluate(&self, requirements: &PaymentRequirements) -> Evaluation {
        let Ok(flow) = requirements.payment_flow() else {
            return Evaluation::Refused(Refusal::UnknownFlow);
        };
        let Some(mechanisms) = self.inner.mechanisms.get(&requirements.scheme) else {
            return Evaluation::Refused(Refusal::UnregisteredScheme);
        };
        if self
            .inner
            .policy
            .schemes
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&requirements.scheme))
        {
            return Evaluation::Refused(Refusal::SchemeNotAllowed);
        }
        if self
            .inner
            .policy
            .networks
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&requirements.network))
        {
            return Evaluation::Refused(Refusal::NetworkNotAllowed);
        }
        let key = asset_key(requirements);
        if self
            .inner
            .policy
            .assets
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&key))
        {
            return Evaluation::Refused(Refusal::AssetNotAllowed);
        }
        let Ok(amount) = requirements.amount.to_u128() else {
            return Evaluation::Refused(Refusal::BadAmount);
        };
        if let Some(maximum) = self.inner.policy.max_amount.get(&key) {
            let maximum = maximum.to_u128().unwrap_or(u128::MAX);
            if amount > maximum {
                return Evaluation::Refused(Refusal::AboveMaximum);
            }
        }
        let Some(mechanism) = mechanisms
            .iter()
            .find(|mechanism| mechanism.supports(requirements))
            .cloned()
        else {
            return Evaluation::Refused(Refusal::Unsupported);
        };
        Evaluation::Acceptable {
            flow,
            amount,
            mechanism,
        }
    }

    fn reserve(&self, host: &str, key: &AssetKey, amount: u128) -> Reserved {
        let Some(budget) = &self.inner.policy.budget else {
            return Reserved::Yes(None);
        };
        let Some(limit) = budget.limits.get(key) else {
            return Reserved::Yes(None);
        };
        let Ok(limit) = limit.to_u128() else {
            return Reserved::Yes(None);
        };
        if amount > limit {
            return Reserved::Exhausted;
        }
        let now = self.inner.clock.now();
        let mut windows = lock(&self.inner.windows);
        let map_key = (host.to_owned(), key.clone());
        if let Some(window) = windows.get_mut(&map_key) {
            if now.saturating_since(window.start) >= budget.window {
                window.start = now;
                window.spent = 0;
                window.generation = window.generation.wrapping_add(1);
            }
            if window
                .spent
                .checked_add(amount)
                .is_none_or(|sum| sum > limit)
            {
                return Reserved::Exhausted;
            }
            window.spent = window.spent.saturating_add(amount);
            return Reserved::Yes(Some(Reservation {
                windows: Arc::clone(&self.inner.windows),
                host: host.to_owned(),
                key: key.clone(),
                amount,
                generation: window.generation,
            }));
        }
        windows.retain(|_, window| now.saturating_since(window.start) < budget.window);
        if windows.len() >= budget.max_hosts {
            return Reserved::TooManyHosts;
        }
        windows.insert(
            map_key,
            Window {
                start: now,
                spent: amount,
                generation: 0,
            },
        );
        drop(windows);
        Reserved::Yes(Some(Reservation {
            windows: Arc::clone(&self.inner.windows),
            host: host.to_owned(),
            key: key.clone(),
            amount,
            generation: 0,
        }))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn asset_key(requirements: &PaymentRequirements) -> AssetKey {
    AssetKey {
        network: requirements.network.clone(),
        asset: requirements.asset.clone(),
    }
}

const fn flow_rank(flow: PaymentFlow) -> usize {
    match flow {
        PaymentFlow::Authorization => 0,
        PaymentFlow::Upfront => 1,
        PaymentFlow::Escrow => 2,
    }
}

fn refusals(outcomes: &[(usize, Evaluation)]) -> Vec<Refusal> {
    outcomes
        .iter()
        .map(|(_, evaluation)| match evaluation {
            Evaluation::Refused(refusal) => *refusal,
            Evaluation::Acceptable { .. } => Refusal::BudgetExhausted,
        })
        .collect()
}

fn budget_refusals(outcomes: &[(usize, Evaluation)]) -> Vec<Refusal> {
    outcomes
        .iter()
        .map(|(_, evaluation)| match evaluation {
            Evaluation::Refused(refusal) => *refusal,
            Evaluation::Acceptable { .. } => Refusal::BudgetExhausted,
        })
        .collect()
}

/// Builds an immutable buyer client.
pub struct ClientBuilder {
    clock: Arc<dyn Clock>,
    mechanisms: BTreeMap<Scheme, Vec<Arc<dyn ClientMechanism>>>,
    duplicate: Option<Scheme>,
    policy: Policy,
}

impl fmt::Debug for ClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("mechanisms", &self.mechanisms.len())
            .finish_non_exhaustive()
    }
}

impl ClientBuilder {
    fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            mechanisms: BTreeMap::new(),
            duplicate: None,
            policy: Policy::default(),
        }
    }

    /// Registers a client mechanism in per-scheme registration order.
    ///
    /// Registering the same concrete mechanism type twice for one scheme
    /// makes [`build`](Self::build) fail with [`BuildError::Duplicate`].
    #[must_use]
    pub fn mechanism(mut self, mechanism: Arc<dyn ClientMechanism>) -> Self {
        let scheme = mechanism.scheme().clone();
        let type_id = mechanism.as_ref().type_id();
        let registered = self.mechanisms.entry(scheme.clone()).or_default();
        if registered
            .iter()
            .any(|existing| existing.as_ref().type_id() == type_id)
        {
            self.duplicate = Some(scheme);
        }
        registered.push(mechanism);
        self
    }

    /// Replaces the payment policy.
    #[must_use]
    pub fn policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Builds the client.
    ///
    /// # Errors
    ///
    /// A [`BuildError`] for no mechanisms, a duplicate mechanism type, or a zero budget
    /// window or host bound.
    pub fn build(self) -> Result<Client, BuildError> {
        if self.mechanisms.is_empty() {
            return Err(BuildError::Empty);
        }
        if let Some(scheme) = self.duplicate {
            return Err(BuildError::Duplicate { scheme });
        }
        if let Some(budget) = &self.policy.budget {
            if budget.window.is_zero() {
                return Err(BuildError::ZeroWindow);
            }
            if budget.max_hosts == 0 {
                return Err(BuildError::ZeroHostLimit);
            }
        }
        Ok(Client {
            inner: Arc::new(Inner {
                clock: self.clock,
                mechanisms: self.mechanisms,
                policy: self.policy,
                windows: Arc::new(Mutex::new(BTreeMap::new())),
            }),
        })
    }
}
