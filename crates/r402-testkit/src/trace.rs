//! The event trace the fakes and the instrumented ledger write and the
//! reference model reads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::error::{FaultKind, Rejection};
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, Observation, Reservation,
    SettledOutcome, SettlementKey, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::SettleResponse;

/// The result of one prepare step, without the mechanism's opaque transaction payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareTrace {
    /// A transaction was prepared.
    Transaction(Broadcast),
    /// A zero charge was validated; nothing will be sent.
    NoCharge {
        /// The payer, when the mechanism knows it.
        payer: Option<String>,
    },
}

/// One observable step of a settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// `SettlementLedger::reserve` returned.
    Reserve {
        /// The key.
        key: SettlementKey,
        /// The caller's claimant.
        claimant: Option<ClaimantKey>,
        /// The requested TTL.
        ttl: Duration,
        /// Whether the error was injected without calling the ledger.
        injected: bool,
        /// The result.
        result: Result<Reservation, LedgerError>,
    },
    /// `SettlementLedger::record_broadcast` returned.
    RecordBroadcast {
        /// The lease used.
        lease: Lease,
        /// The broadcast recorded.
        broadcast: Broadcast,
        /// Whether the error was injected without calling the ledger.
        injected: bool,
        /// The result.
        result: Result<(), LedgerError>,
    },
    /// `SettlementLedger::complete` returned.
    Complete {
        /// The lease used.
        lease: Lease,
        /// The outcome stored.
        outcome: SettledOutcome,
        /// Whether the error was injected without calling the ledger.
        injected: bool,
        /// The result.
        result: Result<Completion, LedgerError>,
    },
    /// `SettlementLedger::release` returned.
    Release {
        /// The lease used.
        lease: Lease,
        /// Whether the error was injected without calling the ledger.
        injected: bool,
        /// The result.
        result: Result<(), LedgerError>,
    },
    /// `Settlement::prepare` returned.
    Prepare {
        /// The settlement key of the request.
        key: SettlementKey,
        /// The result.
        result: Result<Result<PrepareTrace, Rejection>, FaultKind>,
    },
    /// `Settlement::submit` returned.
    Submit {
        /// The transaction submitted.
        tx: TxRef,
        /// Whether the chain accepted the transaction, so that it can
        /// land: the fake chain's ground truth right after submit
        /// returned.
        landed: bool,
        /// The result.
        result: Result<Result<(), Rejection>, FaultKind>,
    },
    /// `Settlement::observe` returned.
    Observe {
        /// The transaction observed.
        tx: TxRef,
        /// The result.
        result: Result<Observation, FaultKind>,
    },
    /// The settlement returned.
    Done(Result<SettleResponse, FaultKind>),
    /// The settlement task was dropped before returning.
    Crashed,
}

/// An event with the task that produced it and the time it happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The task.
    pub task: usize,
    /// The clock reading.
    pub at: UnixTime,
    /// The event.
    pub event: Event,
}

/// A shared, ordered event log. The executor sets the current task before
/// each poll so instrumented components can attribute their events.
pub struct Trace {
    clock: Arc<dyn Clock>,
    task: AtomicUsize,
    records: Mutex<Vec<Record>>,
}

impl std::fmt::Debug for Trace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trace")
            .field("records", &self.records())
            .finish_non_exhaustive()
    }
}

impl Trace {
    /// An empty trace stamped by `clock`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            task: AtomicUsize::new(0),
            records: Mutex::new(Vec::new()),
        })
    }

    /// Attributes the following events to `task`.
    pub fn set_task(&self, task: usize) {
        self.task.store(task, Ordering::SeqCst);
    }

    /// Appends an event of the current task.
    pub fn record(&self, event: Event) {
        let record = Record {
            task: self.task.load(Ordering::SeqCst),
            at: self.clock.now(),
            event,
        };
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record);
    }

    /// A copy of the log.
    #[must_use]
    pub fn records(&self) -> Vec<Record> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
