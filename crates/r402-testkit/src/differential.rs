//! The differential driver: random interleavings of concurrent
//! settlements, with ledger faults and crashes, checked against the
//! reference model.
//!
//! A [`Scenario`] fixes the payments, their chain scripts, the settlements
//! to run and the ledger calls that fail. A schedule (a byte string, from
//! proptest) decides at every step which runnable settlement advances by
//! one await point, when the clock jumps forward, when a settlement is
//! dropped mid-flight (a crash: its future is dropped between two awaits,
//! as when a process dies) and when the next settlement starts. After the
//! schedule the remaining work runs to completion.
//!
//! The run is then checked three ways: every ledger answer must equal the
//! [`ModelLedger`]'s, every settlement's events and response must satisfy
//! [`check_task`], and the write-ahead rules must hold globally: nothing
//! was submitted before it was recorded, no payment landed twice, and no
//! record whose transaction landed was released.
//!
//! A mechanism crate plugs into the driver through [`ScriptedChain`]: it
//! scripts its chain's answers, and the driver schedules its mechanism
//! exactly as it schedules the fake.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use proptest::prelude::*;
use r402_core::BoxFuture;
use r402_core::error::Fault;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::network::Network;
use r402_core::settle::{Backoff, settle};
use r402_core::settlement::{
    ClaimantKey, LedgerError, LedgerStats, Reservation, SettledOutcome, SettlementKey,
    SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{DecodeError, PaymentRequest, SettleResponse};

use crate::fake::{
    ChainScript, InstrumentedLedger, InstrumentedSettlement, ObserveStep, PrepareStep, SubmitStep,
};
use crate::model::{ModelLedger, Violation, check_task};
use crate::runtime::Task;
use crate::time::ManualClock;
use crate::trace::{Event, PrepareTrace, Record, Trace};

/// The start of the scenario clock.
pub const START: UnixTime = UnixTime::from_secs(1_000_000);

/// The seam a mechanism crate implements to plug into the differential
/// driver: a scripted chain provider plus the mechanism under test.
///
/// The chain the provider simulates must follow this contract:
///
/// - `prepare` builds and signs but never sends; its answers come from
///   the payment's [`ChainScript`]. Once the payment's validity window
///   has ended the chain refuses with
///   `invalid_exact_evm_payload_authorization_valid_before`.
/// - `submit` answers by script step, indexed by submit attempt for the
///   payment (the last step repeats, an empty list accepts). A
///   submission after the validity window is refused the same way and
///   never lands. `FaultLanded` means the chain accepted the transaction
///   but the outcome was unknown to the caller; `FaultLost` means it was
///   not accepted and cannot land.
/// - `observe` answers `NotYet` for a transaction the chain does not
///   know (it never accepted it), never `Failed`; a transaction it
///   accepted follows the script's observe steps in order, the last
///   repeating.
pub trait ScriptedChain: Send + Sync + 'static {
    /// The mechanism under test.
    fn mechanism(&self) -> &dyn FacilitatorMechanism;
    /// A request for payment `index` of the scripts the chain was built
    /// with. `settle_amount` is the scenario's settlement-time amount, or
    /// `None` for the chain's default; fixed-price chains may ignore it
    /// because their signed authorization and `accepted` amount must
    /// remain the chain fixture's amount.
    ///
    /// # Errors
    ///
    /// A [`DecodeError`] when the index makes the request undecodable.
    fn request(
        &self,
        index: usize,
        valid_until: UnixTime,
        settle_amount: Option<u64>,
    ) -> Result<PaymentRequest, DecodeError>;
    /// Whether the chain accepted `tx`, so that it can land.
    fn landed(&self, tx: &TxRef) -> bool;
}

/// One payment of a scenario.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payment {
    /// Seconds after [`START`] until the payment can no longer land.
    pub valid_for: u64,
    /// The settlement-time amount, or `None` for the chain's default.
    pub settle_amount: Option<u64>,
    /// How the chain treats it.
    pub script: ChainScript,
}

/// One settle call of a scenario.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// The payment it settles (an index into `payments`).
    pub payment: usize,
    /// The claimant key it carries.
    pub claimant: Option<ClaimantKey>,
}

/// The fixed part of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scenario {
    /// The payments.
    pub payments: Vec<Payment>,
    /// The settlement calls.
    pub settles: Vec<Call>,
    /// Seconds from a settlement's start to its deadline.
    pub deadline: u64,
    /// Zero-based indices of the ledger calls that fail.
    pub ledger_faults: BTreeSet<usize>,
    /// How many settlements the schedule may crash.
    pub crashes: usize,
}

/// What a settlement task of a run did, for coverage reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Returned success.
    Confirmed,
    /// Returned a failure other than the ones below.
    Failed,
    /// Returned `settlement_pending`.
    Pending,
    /// Returned `duplicate_settlement`.
    Duplicate,
    /// Returned a fault.
    Fault,
    /// Its reserve answered `Pending` or `Settled`.
    Reused,
    /// Its prepare was rejected.
    PrepareRejected,
    /// Its prepare faulted.
    PrepareFaulted,
    /// Its `record_broadcast` returned an error.
    RecordFailed,
    /// Its submit was rejected.
    SubmitRejected,
    /// Its submit faulted after the chain accepted the transaction.
    SubmitFaultLanded,
    /// Its submit faulted without the transaction landing.
    SubmitFaultLost,
    /// It acquired a key on which an earlier task's submit was rejected.
    RetriedAfterSubmitRejection,
    /// It answered `settlement_pending` for a transaction that never
    /// landed.
    PendingNeverSent,
    /// Crashed with no own events.
    CrashBeforeReserve,
    /// Crashed with its reserve as its last event.
    CrashAfterReserve,
    /// Crashed with its prepare as its last event.
    CrashAfterPrepare,
    /// Crashed with its record as its last event: the record→submit gap.
    CrashAfterRecord,
    /// Crashed with its submit as its last event.
    CrashAfterSubmit,
    /// Crashed with an observation as its last event.
    CrashWhileObserving,
    /// A claimant replayed its settled success.
    ClaimantReplay,
    /// A claimant reconciled its own pending record after a crash.
    ClaimantReconcileAfterCrash,
    /// A foreign caller received duplicate for a pending record.
    ForeignDuplicatePending,
    /// A foreign caller received duplicate for a settled record.
    ForeignDuplicateSettled,
    /// A keyless call received the single success.
    KeylessWinner,
    /// A keyless call lost to the transition maker.
    KeylessLoser,
}

impl Class {
    /// Every class, in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::Confirmed,
        Self::Failed,
        Self::Pending,
        Self::Duplicate,
        Self::Fault,
        Self::Reused,
        Self::PrepareRejected,
        Self::PrepareFaulted,
        Self::RecordFailed,
        Self::SubmitRejected,
        Self::SubmitFaultLanded,
        Self::SubmitFaultLost,
        Self::RetriedAfterSubmitRejection,
        Self::PendingNeverSent,
        Self::CrashBeforeReserve,
        Self::CrashAfterReserve,
        Self::CrashAfterPrepare,
        Self::CrashAfterRecord,
        Self::CrashAfterSubmit,
        Self::CrashWhileObserving,
        Self::ClaimantReplay,
        Self::ClaimantReconcileAfterCrash,
        Self::ForeignDuplicatePending,
        Self::ForeignDuplicateSettled,
        Self::KeylessWinner,
        Self::KeylessLoser,
    ];

    /// The coverage-reporting name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
            Self::Pending => "pending",
            Self::Duplicate => "duplicate",
            Self::Fault => "fault",
            Self::Reused => "reused",
            Self::PrepareRejected => "prepare_rejected",
            Self::PrepareFaulted => "prepare_faulted",
            Self::RecordFailed => "record_failed",
            Self::SubmitRejected => "submit_rejected",
            Self::SubmitFaultLanded => "submit_fault_landed",
            Self::SubmitFaultLost => "submit_fault_lost",
            Self::RetriedAfterSubmitRejection => "retried_after_submit_rejection",
            Self::PendingNeverSent => "pending_never_sent",
            Self::CrashBeforeReserve => "crash_before_reserve",
            Self::CrashAfterReserve => "crash_after_reserve",
            Self::CrashAfterPrepare => "crash_after_prepare",
            Self::CrashAfterRecord => "crash_after_record",
            Self::CrashAfterSubmit => "crash_after_submit",
            Self::CrashWhileObserving => "crash_while_observing",
            Self::ClaimantReplay => "claimant_replay",
            Self::ClaimantReconcileAfterCrash => "claimant_reconcile_after_crash",
            Self::ForeignDuplicatePending => "foreign_duplicate_pending",
            Self::ForeignDuplicateSettled => "foreign_duplicate_settled",
            Self::KeylessWinner => "keyless_winner",
            Self::KeylessLoser => "keyless_loser",
        }
    }
}

/// Per-class counts over one or more runs, for coverage reporting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    counts: BTreeMap<Class, usize>,
}

impl Summary {
    /// Adds `other`'s counts into this summary.
    pub fn add(&mut self, other: &Self) {
        for (class, count) in &other.counts {
            *self.counts.entry(*class).or_default() += count;
        }
    }

    /// The count of `class`.
    #[must_use]
    pub fn count(&self, class: Class) -> usize {
        self.counts.get(&class).copied().unwrap_or_default()
    }

    /// The classes no settlement task produced.
    #[must_use]
    pub fn missing(&self) -> Vec<Class> {
        Class::ALL
            .iter()
            .copied()
            .filter(|class| self.count(*class) == 0)
            .collect()
    }

    fn bump(&mut self, class: Class) {
        *self.counts.entry(class).or_default() += 1;
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for class in Class::ALL {
            if !first {
                f.write_str(" ")?;
            }
            first = false;
            write!(f, "{}={}", class.name(), self.count(*class))?;
        }
        Ok(())
    }
}

/// Why a run failed.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The model rejected the run.
    #[error("violation: {0:?}")]
    Violation(Violation),
    /// A fake request did not decode.
    #[error("fake request: {0}")]
    Request(#[from] DecodeError),
    /// Settlements remained that can never progress.
    #[error("settlements stuck: {0:?}")]
    Stuck(Vec<usize>),
}

struct Running {
    id: usize,
    payment: usize,
    claimant: Option<ClaimantKey>,
    deadline: UnixTime,
    network: Network,
    task: Task<Result<SettleResponse, Fault>>,
}

/// The settlement driver a differential run starts for every call.
pub type Driver = Box<
    dyn Fn(
        PaymentRequest,
        Option<ClaimantKey>,
    ) -> BoxFuture<'static, Result<SettleResponse, Fault>>,
>;

/// The inputs a settlement driver of [`run_with`] receives.
pub struct Inputs {
    /// The instrumented mechanism shared by the run.
    pub mechanism: Arc<dyn FacilitatorMechanism>,
    /// The instrumented ledger shared by the run.
    pub ledger: Arc<dyn SettlementLedger>,
    /// The run's manual clock.
    pub clock: Arc<ManualClock>,
    /// The observation backoff the driver must use.
    pub backoff: Backoff,
    /// Seconds from a settlement's start to its deadline.
    pub deadline_secs: u64,
}

impl std::fmt::Debug for Inputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inputs").finish_non_exhaustive()
    }
}

/// Runs `scenario` under `schedule` with the core settlement driver.
///
/// # Errors
///
/// A [`RunError`] describing the first broken rule.
pub fn run<L, C>(
    scenario: &Scenario,
    schedule: &[u8],
    make_ledger: impl Fn(Arc<dyn Clock>) -> L,
    make_chain: impl Fn(&[ChainScript]) -> Result<C, DecodeError>,
) -> Result<Summary, RunError>
where
    L: SettlementLedger + 'static,
    C: ScriptedChain,
{
    drive(
        scenario,
        schedule,
        make_ledger,
        |scripts, _| make_chain(scripts),
        core_driver,
    )
}

fn core_driver(inputs: Inputs) -> Driver {
    Box::new(move |request, claimant| {
        let (mechanism, ledger, clock) = (
            Arc::clone(&inputs.mechanism),
            Arc::clone(&inputs.ledger),
            Arc::clone(&inputs.clock),
        );
        let deadline = inputs
            .clock
            .now()
            .saturating_add(Duration::from_secs(inputs.deadline_secs));
        let backoff = inputs.backoff;
        Box::pin(async move {
            settle(
                &request,
                claimant.as_ref(),
                mechanism.settlement(),
                ledger.as_ref(),
                clock.as_ref(),
                clock.as_ref(),
                deadline,
                backoff,
            )
            .await
        })
    })
}

/// Runs `scenario` under `schedule`, then checks the run against the
/// reference model.
///
/// The ledger built by `make_ledger` is wrapped by an
/// [`InstrumentedLedger`]; the chain built by `make_chain` is driven
/// through an [`InstrumentedSettlement`]. Every settlement's future comes
/// from the driver `make_driver` builds from the run's shared inputs.
///
/// # Errors
///
/// A [`RunError`] describing the first broken rule.
pub fn run_with<L, C>(
    scenario: &Scenario,
    schedule: &[u8],
    make_ledger: impl Fn(Arc<dyn Clock>) -> L,
    make_chain: impl Fn(&[ChainScript]) -> Result<C, DecodeError>,
    make_driver: impl FnOnce(Inputs) -> Driver,
) -> Result<Summary, RunError>
where
    L: SettlementLedger + 'static,
    C: ScriptedChain,
{
    drive(
        scenario,
        schedule,
        make_ledger,
        |scripts, _| make_chain(scripts),
        make_driver,
    )
}

/// Runs `scenario` under `schedule` with the core settlement driver, with
/// the scenario clock available to the chain constructor.
///
/// A mechanism whose validity window is clock-derived (SVM blockhash
/// lifetime) needs the same clock in its scripted chain as the ledger and
/// trace use. Prefer [`run`] when the chain does not need the clock.
///
/// # Errors
///
/// A [`RunError`] describing the first broken rule.
pub fn run_clocked<L, C>(
    scenario: &Scenario,
    schedule: &[u8],
    make_ledger: impl Fn(Arc<dyn Clock>) -> L,
    make_chain: impl Fn(&[ChainScript], Arc<dyn Clock>) -> Result<C, DecodeError>,
) -> Result<Summary, RunError>
where
    L: SettlementLedger + 'static,
    C: ScriptedChain,
{
    drive(scenario, schedule, make_ledger, make_chain, core_driver)
}

fn drive<L, C>(
    scenario: &Scenario,
    schedule: &[u8],
    make_ledger: impl Fn(Arc<dyn Clock>) -> L,
    make_chain: impl Fn(&[ChainScript], Arc<dyn Clock>) -> Result<C, DecodeError>,
    make_driver: impl FnOnce(Inputs) -> Driver,
) -> Result<Summary, RunError>
where
    L: SettlementLedger + 'static,
    C: ScriptedChain,
{
    let clock = Arc::new(ManualClock::new(START));
    let trace_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let trace = Trace::new(trace_clock);
    let scripts: Vec<ChainScript> = scenario.payments.iter().map(|p| p.script.clone()).collect();
    let chain_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let chain = Arc::new(make_chain(&scripts, chain_clock)?);
    let settlement = Arc::new(InstrumentedSettlement::new(
        Arc::clone(&chain),
        Arc::clone(&trace),
    ));
    let make_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let inner: Arc<dyn SettlementLedger> = Arc::new(make_ledger(make_clock));
    let raw = Arc::clone(&inner);
    let ledger: Arc<dyn SettlementLedger> = Arc::new(InstrumentedLedger::new(
        inner,
        Arc::clone(&trace),
        scenario.ledger_faults.clone(),
    ));
    let mechanism: Arc<dyn FacilitatorMechanism> = settlement;
    let driver = make_driver(Inputs {
        mechanism,
        ledger: Arc::clone(&ledger),
        clock: Arc::clone(&clock),
        backoff: Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(4),
        },
        deadline_secs: scenario.deadline,
    });
    let requests = scenario
        .payments
        .iter()
        .enumerate()
        .map(|(i, p)| {
            chain.request(
                i,
                START.saturating_add(Duration::from_secs(p.valid_for)),
                p.settle_amount,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let start = |id: usize| -> Option<Running> {
        let call = scenario.settles.get(id)?;
        let request = requests.get(call.payment)?.clone();
        let deadline = clock
            .now()
            .saturating_add(Duration::from_secs(scenario.deadline));
        let network = request.payment_requirements.network.clone();
        let task = Task::new(driver(request, call.claimant.clone()));
        Some(Running {
            id,
            payment: call.payment,
            claimant: call.claimant.clone(),
            deadline,
            network,
            task,
        })
    };

    let mut scheduler = Scheduler {
        live: Vec::new(),
        started: 0,
        crashes: scenario.crashes,
        deadlines: BTreeMap::new(),
        trace: &trace,
        clock: &clock,
        start: Box::new(start),
    };
    for &byte in schedule {
        scheduler.step_byte(byte);
    }
    scheduler.drain().map_err(RunError::Stuck)?;

    let at = clock.now();
    let stats = run_stats(raw, &clock);
    check(&trace.records(), &scheduler.deadlines, stats.as_ref(), at).map_err(RunError::Violation)
}

/// Drives the inner ledger's `stats` to completion on the run's clock;
/// `None` when it can never progress. Ledgers whose calls complete within
/// the poll that issued them (the contract the driver's ledger wrappers
/// keep) answer on the first poll.
fn run_stats(
    ledger: Arc<dyn SettlementLedger>,
    clock: &ManualClock,
) -> Option<Result<LedgerStats, LedgerError>> {
    let mut task = Task::new(async move { ledger.stats().await });
    loop {
        if task.flag.is_set()
            && let Poll::Ready(result) = task.poll()
        {
            return Some(result);
        }
        if !task.flag.is_set() {
            clock.advance_to(clock.next_wake()?);
        }
    }
}

#[derive(Clone, Debug)]
struct TaskMeta {
    deadline: UnixTime,
    network: Network,
    payment: usize,
    claimant: Option<ClaimantKey>,
}

/// The interleaving state of a run: the live settlements, how many were
/// started, how many crashes remain, and each settlement's deadline.
struct Scheduler<'a> {
    live: Vec<Running>,
    started: usize,
    crashes: usize,
    deadlines: BTreeMap<usize, TaskMeta>,
    trace: &'a Trace,
    clock: &'a ManualClock,
    start: Box<dyn Fn(usize) -> Option<Running> + 'a>,
}

/// Polls the settlement at `index` once, returning whether it finished.
fn poll_at(trace: &Trace, live: &mut [Running], index: usize) -> bool {
    live.get_mut(index)
        .is_some_and(|running| poll(trace, running))
}

/// Polls one settlement once, returning whether it finished.
fn poll(trace: &Trace, running: &mut Running) -> bool {
    trace.set_task(running.id);
    match running.task.poll() {
        Poll::Ready(result) => {
            trace.record(Event::Done(result.map_err(|fault| fault.kind())));
            true
        }
        Poll::Pending => false,
    }
}

impl Scheduler<'_> {
    /// Starts the next settlement, returning whether one was started.
    fn begin(&mut self) -> bool {
        if let Some(running) = (self.start)(self.started) {
            self.deadlines.insert(
                running.id,
                TaskMeta {
                    deadline: running.deadline,
                    network: running.network.clone(),
                    payment: running.payment,
                    claimant: running.claimant.clone(),
                },
            );
            self.live.push(running);
            self.started += 1;
            true
        } else {
            false
        }
    }

    /// Advances the run by one schedule byte.
    fn step_byte(&mut self, byte: u8) {
        let trace = self.trace;
        let arg = usize::from(byte >> 3);
        match byte % 8 {
            0..=4 => {
                let runnable: Vec<usize> = self
                    .live
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.task.flag.is_set())
                    .map(|(i, _)| i)
                    .collect();
                if let Some(&index) = runnable.get(arg % runnable.len().max(1))
                    && let Some(running) = self.live.get_mut(index)
                    && poll(trace, running)
                {
                    self.live.remove(index);
                }
            }
            5 => self
                .clock
                .advance(Duration::from_secs(u64::from(byte >> 3) % 4 + 1)),
            6 if self.crashes > 0 && !self.live.is_empty() => {
                let running = self.live.remove(arg % self.live.len());
                trace.set_task(running.id);
                drop(running.task);
                trace.record(Event::Crashed);
                self.crashes -= 1;
            }
            _ => {
                self.begin();
            }
        }
    }

    /// Polls the first runnable settlement once, returning whether any
    /// was runnable.
    fn poll_runnable(&mut self) -> bool {
        let Some(index) = self.live.iter().position(|r| r.task.flag.is_set()) else {
            return false;
        };
        let trace = self.trace;
        if poll_at(trace, &mut self.live, index) {
            self.live.remove(index);
        }
        true
    }

    /// Runs the remaining work to completion after the schedule.
    ///
    /// # Errors
    ///
    /// The ids of the settlements that can never progress.
    fn drain(&mut self) -> Result<(), Vec<usize>> {
        loop {
            if self.poll_runnable() {
                continue;
            }
            if self.begin() {
                continue;
            }
            if let Some(wake) = self.clock.next_wake() {
                self.clock.advance_to(wake);
                continue;
            }
            if self.live.is_empty() {
                return Ok(());
            }
            return Err(self.live.iter().map(|r| r.id).collect());
        }
    }
}

/// What the global scan of a trace collects.
struct Scan {
    prepared_keys: BTreeMap<String, SettlementKey>,
    landed_txs: BTreeSet<String>,
}

/// Checks the write-ahead global rules and collects the transactions the
/// chain accepted.
fn scan(records: &[Record]) -> Result<Scan, Violation> {
    let mut prepared_keys: BTreeMap<String, SettlementKey> = BTreeMap::new();
    for record in records {
        if let Event::Prepare {
            key,
            result: Ok(Ok(PrepareTrace::Transaction(broadcast))),
        } = &record.event
        {
            prepared_keys.insert(broadcast.tx.as_str().to_owned(), key.clone());
        }
    }
    let mut recorded_txs: BTreeSet<String> = BTreeSet::new();
    let mut lease_records: BTreeMap<(SettlementKey, u64), Vec<String>> = BTreeMap::new();
    let mut landed_txs: BTreeSet<String> = BTreeSet::new();
    for record in records {
        match &record.event {
            Event::RecordBroadcast {
                lease,
                broadcast,
                injected: false,
                result: Ok(()),
            } => {
                recorded_txs.insert(broadcast.tx.as_str().to_owned());
                lease_records
                    .entry((lease.key().clone(), lease.token()))
                    .or_default()
                    .push(broadcast.tx.as_str().to_owned());
            }
            Event::Submit { tx, landed, .. } => {
                if *landed {
                    landed_txs.insert(tx.as_str().to_owned());
                }
                if !recorded_txs.contains(tx.as_str()) {
                    return Err(Violation {
                        rule: "write-ahead: a transaction was submitted before the ledger recorded it",
                        record: Some(Box::new(record.clone())),
                    });
                }
            }
            _ => {}
        }
    }
    let mut landed_per_key: BTreeMap<SettlementKey, BTreeSet<String>> = BTreeMap::new();
    for tx in &landed_txs {
        if let Some(key) = prepared_keys.get(tx) {
            landed_per_key
                .entry(key.clone())
                .or_default()
                .insert(tx.clone());
        }
    }
    if landed_per_key.values().any(|txs| txs.len() > 1) {
        return Err(Violation {
            rule: "a payment landed twice",
            record: None,
        });
    }
    for record in records {
        if let Event::Release {
            lease,
            injected: false,
            result: Ok(()),
        } = &record.event
            && lease_records
                .get(&(lease.key().clone(), lease.token()))
                .is_some_and(|txs| txs.iter().any(|tx| landed_txs.contains(tx)))
        {
            return Err(Violation {
                rule: "released a record whose transaction landed",
                record: Some(Box::new(record.clone())),
            });
        }
    }
    Ok(Scan {
        prepared_keys,
        landed_txs,
    })
}

/// The tasks that acquired a key on which an earlier task's submit was
/// rejected.
fn retried_after_submit_rejection(records: &[Record], scan: &Scan) -> BTreeSet<usize> {
    let mut rejected: BTreeMap<SettlementKey, usize> = BTreeMap::new();
    let mut retried = BTreeSet::new();
    for record in records {
        match &record.event {
            Event::Submit {
                tx,
                result: Ok(Err(_)),
                ..
            } => {
                if let Some(key) = scan.prepared_keys.get(tx.as_str()) {
                    rejected.insert(key.clone(), record.task);
                }
            }
            Event::Reserve {
                result: Ok(Reservation::Acquired(lease)),
                ..
            } if rejected
                .get(lease.key())
                .is_some_and(|task| *task != record.task) =>
            {
                retried.insert(record.task);
            }
            _ => {}
        }
    }
    retried
}

/// The behavioral classes of one task's own events.
fn behavior(summary: &mut Summary, own: &[Record]) {
    if own.iter().any(|r| {
        matches!(
            &r.event,
            Event::Reserve {
                result: Ok(Reservation::Pending { .. } | Reservation::Settled { .. }),
                ..
            }
        )
    }) {
        summary.bump(Class::Reused);
    }
    for record in own {
        match &record.event {
            Event::Prepare {
                result: Ok(Err(_)), ..
            } => summary.bump(Class::PrepareRejected),
            Event::Prepare { result: Err(_), .. } => summary.bump(Class::PrepareFaulted),
            Event::RecordBroadcast { result: Err(_), .. } => summary.bump(Class::RecordFailed),
            Event::Submit {
                result: Ok(Err(_)), ..
            } => summary.bump(Class::SubmitRejected),
            Event::Submit {
                result: Err(_),
                landed,
                ..
            } => summary.bump(if *landed {
                Class::SubmitFaultLanded
            } else {
                Class::SubmitFaultLost
            }),
            _ => {}
        }
    }
}

/// The crash class of a task, by its last own event before `Crashed`.
fn crash_class(own: &[Record]) -> Class {
    let last = own
        .iter()
        .take_while(|r| r.event != Event::Crashed)
        .last()
        .map(|r| &r.event);
    match last {
        Some(Event::Reserve { .. }) => Class::CrashAfterReserve,
        Some(Event::Prepare { .. }) => Class::CrashAfterPrepare,
        Some(Event::RecordBroadcast { .. }) => Class::CrashAfterRecord,
        Some(Event::Submit { .. }) => Class::CrashAfterSubmit,
        Some(Event::Observe { .. }) => Class::CrashWhileObserving,
        None | Some(_) => Class::CrashBeforeReserve,
    }
}

/// The outcome class of a finished task.
fn outcome_class(summary: &mut Summary, response: &SettleResponse, scan: &Scan) {
    if response.success {
        summary.bump(Class::Confirmed);
        return;
    }
    match response.error_reason.as_deref() {
        Some("settlement_pending") => {
            summary.bump(Class::Pending);
            if !response.transaction.is_empty() && !scan.landed_txs.contains(&response.transaction)
            {
                summary.bump(Class::PendingNeverSent);
            }
        }
        Some("duplicate_settlement") => summary.bump(Class::Duplicate),
        _ => summary.bump(Class::Failed),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Own,
    Foreign,
    Open,
}

fn claim_of(stored: Option<&ClaimantKey>, caller: Option<&ClaimantKey>) -> Claim {
    match stored {
        Some(key) if Some(key) == caller => Claim::Own,
        Some(_) => Claim::Foreign,
        None => Claim::Open,
    }
}

fn task_claim(own: &[Record]) -> Option<Claim> {
    let record = own
        .iter()
        .find(|record| matches!(record.event, Event::Reserve { .. }))?;
    let Event::Reserve {
        claimant, result, ..
    } = &record.event
    else {
        return None;
    };
    match result {
        Ok(Reservation::Acquired(_)) => Some(if claimant.is_some() {
            Claim::Own
        } else {
            Claim::Open
        }),
        Ok(
            Reservation::Pending {
                claimant: stored, ..
            }
            | Reservation::Settled {
                claimant: stored, ..
            },
        ) => Some(claim_of(stored.as_ref(), claimant.as_ref())),
        _ => None,
    }
}

fn acquirer_crashed(records: &[Record], reserve: &Record, key: &SettlementKey) -> bool {
    let Some(position) = records.iter().position(|record| record == reserve) else {
        return false;
    };
    let acquirer = records
        .get(..position)
        .unwrap_or_default()
        .iter()
        .rev()
        .find_map(|record| {
            if let Event::Reserve {
                result: Ok(Reservation::Acquired(lease)),
                ..
            } = &record.event
                && lease.key() == key
            {
                return Some(record.task);
            }
            None
        });
    acquirer.is_some_and(|task| {
        records
            .iter()
            .any(|record| record.task == task && record.event == Event::Crashed)
    })
}

fn claimant_coverage(
    summary: &mut Summary,
    records: &[Record],
    own: &[Record],
    response: &SettleResponse,
) {
    let Some(reserve) = own
        .iter()
        .find(|record| matches!(record.event, Event::Reserve { .. }))
    else {
        return;
    };
    let Some(claim) = task_claim(own) else {
        return;
    };
    let Event::Reserve { result, .. } = &reserve.event else {
        return;
    };
    if response.success {
        if claim == Claim::Open {
            summary.bump(Class::KeylessWinner);
        }
        match result {
            Ok(Reservation::Settled { .. }) if claim == Claim::Own => {
                summary.bump(Class::ClaimantReplay);
            }
            Ok(Reservation::Pending { .. })
                if claim == Claim::Own && pending_after_crash(records, reserve, result) =>
            {
                summary.bump(Class::ClaimantReconcileAfterCrash);
            }
            _ => {}
        }
        return;
    }
    if response.error_reason.as_deref() != Some("duplicate_settlement") {
        return;
    }
    if claim == Claim::Open && !response.transaction.is_empty() {
        summary.bump(Class::KeylessLoser);
    }
    match (result, claim) {
        (Ok(Reservation::Pending { .. }), Claim::Foreign) => {
            summary.bump(Class::ForeignDuplicatePending);
        }
        (
            Ok(Reservation::Settled {
                outcome: SettledOutcome::Confirmed { .. },
                ..
            }),
            Claim::Foreign,
        ) => {
            summary.bump(Class::ForeignDuplicateSettled);
        }
        _ => {}
    }
}

fn pending_after_crash(
    records: &[Record],
    reserve: &Record,
    result: &Result<Reservation, LedgerError>,
) -> bool {
    match result {
        Ok(Reservation::Pending { lease, .. }) => acquirer_crashed(records, reserve, lease.key()),
        _ => false,
    }
}

/// Checks that one payment's nonzero success reaches at most one claimant.
///
/// Values are `(claimant, counts_as_charge)`; no-charge successes are
/// deliveryless zero outcomes and never count as charges.
///
/// # Errors
///
/// A [`Violation`] when distinct claimants (or distinct keyless winners)
/// received a nonzero success for one payment.
pub fn check_success_reach(
    successes: &BTreeMap<usize, Vec<(Option<ClaimantKey>, bool)>>,
) -> Result<(), Violation> {
    for outcomes in successes.values() {
        let claimants: Vec<Option<ClaimantKey>> = outcomes
            .iter()
            .filter(|(_, counts_as_charge)| *counts_as_charge)
            .map(|(claimant, _)| claimant.clone())
            .collect();
        let unique = claimants.len() <= 1;
        let same_keyed = claimants
            .first()
            .is_some_and(|first| first.is_some() && claimants.iter().all(|key| key == first));
        if !unique && !same_keyed {
            return Err(Violation {
                rule: "a payment's nonzero success reached more than one claimant",
                record: None,
            });
        }
    }
    Ok(())
}

fn counts_as_charge(response: &SettleResponse) -> bool {
    response
        .amount
        .as_ref()
        .is_none_or(|amount| amount.as_str().bytes().any(|digit| digit != b'0'))
}

fn check(
    records: &[Record],
    deadlines: &BTreeMap<usize, TaskMeta>,
    stats: Option<&Result<LedgerStats, LedgerError>>,
    at: UnixTime,
) -> Result<Summary, Violation> {
    let mut model = ModelLedger::new(usize::MAX);
    records.iter().try_for_each(|record| model.apply(record))?;

    let actual = stats.and_then(|stats| stats.as_ref().ok());
    if actual != Some(&model.stats(at)) {
        return Err(Violation {
            rule: "ledger: stats differ from the model",
            record: None,
        });
    }

    let scan = scan(records)?;
    let retried = retried_after_submit_rejection(records, &scan);

    let mut summary = Summary::default();
    let mut successes: BTreeMap<usize, Vec<(Option<ClaimantKey>, bool)>> = BTreeMap::new();
    for (&task, meta) in deadlines {
        let own: Vec<Record> = records.iter().filter(|r| r.task == task).cloned().collect();
        behavior(&mut summary, &own);
        if retried.contains(&task) {
            summary.bump(Class::RetriedAfterSubmitRejection);
        }
        match check_task(&own, &meta.network, meta.deadline)? {
            None => summary.bump(crash_class(&own)),
            Some(Err(_)) => summary.bump(Class::Fault),
            Some(Ok(response)) => {
                if response.success {
                    successes
                        .entry(meta.payment)
                        .or_default()
                        .push((meta.claimant.clone(), counts_as_charge(&response)));
                }
                claimant_coverage(&mut summary, records, &own, &response);
                outcome_class(&mut summary, &response, &scan);
            }
        }
    }
    check_success_reach(&successes)?;
    Ok(summary)
}

fn observe_step() -> impl Strategy<Value = ObserveStep> {
    prop_oneof![
        4 => Just(ObserveStep::NotYet),
        2 => Just(ObserveStep::Fault),
        3 => Just(ObserveStep::Confirmed),
        2 => Just(ObserveStep::Failed),
        1 => Just(ObserveStep::Hang),
    ]
}

fn chain_script() -> impl Strategy<Value = ChainScript> {
    let prepare = prop_oneof![
        6 => Just(PrepareStep::Sign),
        1 => Just(PrepareStep::Reject),
        1 => Just(PrepareStep::Fault),
    ];
    let submit_step = prop_oneof![
        5 => Just(SubmitStep::Accept),
        1 => Just(SubmitStep::Reject),
        1 => Just(SubmitStep::FaultLanded),
        1 => Just(SubmitStep::FaultLost),
    ];
    (
        prepare,
        proptest::collection::vec(submit_step, 0..3),
        proptest::collection::vec(observe_step(), 0..5),
    )
        .prop_map(|(prepare, submit, observe)| ChainScript {
            prepare,
            submit,
            observe,
        })
}

fn claimant_key(value: &'static str) -> impl Strategy<Value = ClaimantKey> {
    Just(value).prop_filter_map("a valid claimant key", |value| ClaimantKey::new(value).ok())
}

fn settle_amount_strategy() -> impl Strategy<Value = Option<u64>> {
    prop_oneof![
        6 => Just(None),
        1 => Just(Some(0_u64)),
        2 => (1_u64..1000).prop_map(Some),
    ]
}

fn claimant_strategy() -> impl Strategy<Value = Option<ClaimantKey>> {
    prop_oneof![
        1 => Just(None),
        2 => claimant_key("A").prop_map(Some),
        1 => claimant_key("B").prop_map(Some),
    ]
}

fn call_strategy(payments: usize) -> impl Strategy<Value = Call> {
    (0..payments, claimant_strategy()).prop_map(|(payment, claimant)| Call { payment, claimant })
}

/// The scenario strategy of the differential test.
pub fn scenarios() -> impl Strategy<Value = Scenario> {
    proptest::collection::vec((2_u64..25, chain_script(), settle_amount_strategy()), 1..4)
        .prop_flat_map(|payments| {
            let n = payments.len();
            (
                Just(payments),
                proptest::collection::vec(call_strategy(n), 1..7),
                3_u64..12,
                proptest::collection::btree_set(0_usize..30, 0..4),
                0_usize..3,
            )
        })
        .prop_map(
            |(payments, settles, deadline, ledger_faults, crashes)| Scenario {
                payments: payments
                    .into_iter()
                    .map(|(valid_for, script, settle_amount)| Payment {
                        valid_for,
                        settle_amount,
                        script,
                    })
                    .collect(),
                settles,
                deadline,
                ledger_faults: ledger_faults.into_iter().collect::<BTreeSet<_>>(),
                crashes,
            },
        )
}

/// The schedule strategy of the differential test.
pub fn schedules() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..120)
}
