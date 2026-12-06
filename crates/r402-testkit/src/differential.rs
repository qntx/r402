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
//! [`check_task`], and no payment may be broadcast successfully twice.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use r402_core::error::Fault;
use r402_core::settle::{Backoff, settle};
use r402_core::settlement::{Reservation, SettlementKey, SettlementLedger};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{DecodeError, SettleResponse};

use crate::fake::{ChainScript, FakeMechanism, InstrumentedLedger, request};
use crate::model::{ModelLedger, Violation, check_task};
use crate::runtime::Task;
use crate::time::ManualClock;
use crate::trace::{Event, Record, Trace};

/// The start of the scenario clock.
pub const START: UnixTime = UnixTime::from_secs(1_000_000);

/// One payment of a scenario.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payment {
    /// Seconds after [`START`] until the payment can no longer land.
    pub valid_for: u64,
    /// How the chain treats it.
    pub script: ChainScript,
}

/// The fixed part of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scenario {
    /// The payments.
    pub payments: Vec<Payment>,
    /// The payment each settlement settles (indices into `payments`).
    pub settles: Vec<usize>,
    /// Seconds from a settlement's start to its deadline.
    pub deadline: u64,
    /// Zero-based indices of the ledger calls that fail.
    pub ledger_faults: BTreeSet<usize>,
    /// How many settlements the schedule may crash.
    pub crashes: usize,
}

/// Counts over one run, for coverage reporting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Settlements that returned success.
    pub confirmed: usize,
    /// Settlements that returned a failure other than the two below.
    pub failed: usize,
    /// Settlements that returned `settlement_pending`.
    pub pending: usize,
    /// Settlements that returned `duplicate_settlement`.
    pub duplicate: usize,
    /// Settlements that returned a fault.
    pub faults: usize,
    /// Settlements dropped before returning.
    pub crashed: usize,
    /// Settlements that replayed a stored outcome or reconciled a pending
    /// one.
    pub reused: usize,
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
    deadline: UnixTime,
    task: Task<Result<SettleResponse, Fault>>,
}

/// Runs `scenario` under `schedule` against the ledger built by `make`
/// (wrapped by an [`InstrumentedLedger`]), then checks the run against the
/// reference model.
///
/// # Errors
///
/// A [`RunError`] describing the first broken rule.
pub fn run<L, F>(scenario: &Scenario, schedule: &[u8], make: F) -> Result<Summary, RunError>
where
    L: SettlementLedger + 'static,
    F: Fn(Arc<dyn Clock>) -> L,
{
    let clock = Arc::new(ManualClock::new(START));
    let trace_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let trace = Trace::new(trace_clock);
    let scripts: BTreeMap<String, ChainScript> = scenario
        .payments
        .iter()
        .enumerate()
        .map(|(i, p)| (i.to_string(), p.script.clone()))
        .collect();
    let mechanism = Arc::new(FakeMechanism::new(scripts, Arc::clone(&trace))?);
    let make_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let inner: Arc<dyn SettlementLedger> = Arc::new(make(make_clock));
    let ledger: Arc<dyn SettlementLedger> = Arc::new(InstrumentedLedger::new(
        inner,
        Arc::clone(&trace),
        scenario.ledger_faults.clone(),
    ));
    let requests = scenario
        .payments
        .iter()
        .enumerate()
        .map(|(i, p)| {
            request(
                &i.to_string(),
                START.saturating_add(Duration::from_secs(p.valid_for)),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let start = |id: usize| -> Option<Running> {
        let payment = *scenario.settles.get(id)?;
        let request = requests.get(payment)?.clone();
        let deadline = clock
            .now()
            .saturating_add(Duration::from_secs(scenario.deadline));
        let (mechanism, ledger, clock) = (
            Arc::clone(&mechanism),
            Arc::clone(&ledger),
            Arc::clone(&clock),
        );
        let backoff = Backoff {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(4),
        };
        let task = Task::new(async move {
            settle(
                &request,
                mechanism.as_ref(),
                ledger.as_ref(),
                clock.as_ref(),
                clock.as_ref(),
                deadline,
                backoff,
            )
            .await
        });
        Some(Running { id, deadline, task })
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

    check(&trace.records(), &scheduler.deadlines).map_err(RunError::Violation)
}

/// The interleaving state of a run: the live settlements, how many were
/// started, how many crashes remain, and each settlement's deadline.
struct Scheduler<'a> {
    live: Vec<Running>,
    started: usize,
    crashes: usize,
    deadlines: BTreeMap<usize, UnixTime>,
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
            self.deadlines.insert(running.id, running.deadline);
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

fn check(records: &[Record], deadlines: &BTreeMap<usize, UnixTime>) -> Result<Summary, Violation> {
    let mut model = ModelLedger::new(usize::MAX);
    records.iter().try_for_each(|record| model.apply(record))?;

    let mut summary = Summary::default();
    let network = crate::fake::requirements()
        .map(|r| r.network)
        .map_err(|_| Violation {
            rule: "fake network",
            record: None,
        })?;
    for (&task, &deadline) in deadlines {
        let own: Vec<Record> = records.iter().filter(|r| r.task == task).cloned().collect();
        let reused = own.iter().any(|r| {
            matches!(
                &r.event,
                Event::Reserve {
                    result: Ok(Reservation::Pending { .. } | Reservation::Settled(_)),
                    ..
                }
            )
        });
        summary.reused += usize::from(reused);
        match check_task(&own, &network, deadline)? {
            None => summary.crashed += 1,
            Some(Err(_)) => summary.faults += 1,
            Some(Ok(response)) if response.success => summary.confirmed += 1,
            Some(Ok(response)) => match response.error_reason.as_deref() {
                Some("settlement_pending") => summary.pending += 1,
                Some("duplicate_settlement") => summary.duplicate += 1,
                _ => summary.failed += 1,
            },
        }
    }

    let mut sent: BTreeMap<SettlementKey, usize> = BTreeMap::new();
    for record in records {
        if let Event::Broadcast {
            key,
            result: Ok(Ok(_)),
        } = &record.event
        {
            let count = sent.entry(key.clone()).or_default();
            *count += 1;
            if *count > 1 {
                return Err(Violation {
                    rule: "a payment was broadcast twice",
                    record: Some(Box::new(record.clone())),
                });
            }
        }
    }
    Ok(summary)
}
