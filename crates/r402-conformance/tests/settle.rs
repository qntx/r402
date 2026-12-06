//! The settlement state machine, rules 1–5 of architecture §4.6, and the
//! `settlement_pending` semantics of core specification §9.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use r402_core::error::{ErrorCode, Fault, FaultKind};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::settle::{Backoff, SettleJob, settle, spawn_settle};
use r402_core::settlement::{Broadcast, Reservation, SettlementKey, SettlementLedger, TxRef};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{PaymentRequest, SettleResponse};
use r402_testkit::fake::{
    ChainScript, FakeMechanism, InstrumentedLedger, ObserveStep, PAYER, request,
};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use r402_testkit::trace::{Event, Trace};

const T0: UnixTime = UnixTime::from_secs(1_000);
const BACKOFF: Backoff = Backoff {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(4),
};

struct World {
    clock: Arc<ManualClock>,
    runtime: Arc<ManualRuntime>,
    trace: Arc<Trace>,
    mechanism: Arc<FakeMechanism>,
    ledger: Arc<dyn SettlementLedger>,
}

impl World {
    fn new(scripts: &[(&str, ChainScript)], ledger_faults: &[usize]) -> Self {
        let clock = Arc::new(ManualClock::new(T0));
        let trace_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        let trace = Trace::new(trace_clock);
        let scripts: BTreeMap<String, ChainScript> = scripts
            .iter()
            .map(|(n, s)| ((*n).to_owned(), s.clone()))
            .collect();
        let mechanism = Arc::new(FakeMechanism::new(scripts, Arc::clone(&trace)).unwrap());
        let ledger_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        let inner: Arc<dyn SettlementLedger> = Arc::new(MemoryLedger::new(64, ledger_clock));
        let faults: BTreeSet<usize> = ledger_faults.iter().copied().collect();
        let ledger: Arc<dyn SettlementLedger> =
            Arc::new(InstrumentedLedger::new(inner, Arc::clone(&trace), faults));
        Self {
            runtime: ManualRuntime::new(Arc::clone(&clock)),
            clock,
            trace,
            mechanism,
            ledger,
        }
    }

    fn settle(&self, request: &PaymentRequest, deadline_in: u64) -> Result<SettleResponse, Fault> {
        let (request, mechanism, ledger, clock) = (
            request.clone(),
            Arc::clone(&self.mechanism),
            Arc::clone(&self.ledger),
            Arc::clone(&self.clock),
        );
        let deadline = self
            .clock
            .now()
            .saturating_add(Duration::from_secs(deadline_in));
        self.runtime.block_on(async move {
            settle(
                &request,
                mechanism.settlement(),
                ledger.as_ref(),
                clock.as_ref(),
                clock.as_ref(),
                deadline,
                BACKOFF,
            )
            .await
        })
    }

    fn reserve(&self, key: &str) -> Reservation {
        let (ledger, key) = (
            Arc::clone(&self.ledger),
            SettlementKey::new(format!("fake:{key}")),
        );
        self.runtime
            .block_on(async move { ledger.reserve(&key, Duration::from_secs(60)).await })
            .unwrap()
    }

    fn events(&self, f: impl Fn(&Event) -> bool) -> Vec<(UnixTime, Event)> {
        self.trace
            .records()
            .into_iter()
            .filter(|r| f(&r.event))
            .map(|r| (r.at, r.event))
            .collect()
    }
}

const fn valid(secs: u64) -> UnixTime {
    T0.saturating_add(Duration::from_secs(secs))
}

fn send(steps: &[ObserveStep]) -> ChainScript {
    ChainScript::Send(steps.to_vec())
}

/// req: CORE-124
#[test]
fn rule_1_a_settled_payment_is_replayed() {
    let world = World::new(&[], &[]);
    let paid = request("a", valid(60)).unwrap();
    let first = world.settle(&paid, 10).unwrap();
    let second = world.settle(&paid, 10).unwrap();
    assert!(first.success);
    assert_eq!(first, second, "the stored outcome is replayed");
    assert_eq!(world.mechanism.sent("a"), 1, "never broadcast twice");
}

#[test]
fn rule_1_a_settle_in_flight_gets_duplicate_settlement() {
    let world = World::new(&[], &[]);
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "another process holds the key"
    );
    let response = world.settle(&request("a", valid(60)).unwrap(), 10).unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    assert_eq!(response.transaction, "");
    assert_eq!(world.mechanism.sent("a"), 0);
}

/// req: CORE-122
#[test]
fn rule_1_a_pending_payment_is_reconciled_not_rebroadcast() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let Reservation::Acquired(lease) = world.reserve("a") else {
        panic!("key not free")
    };
    let broadcast = Broadcast {
        tx: TxRef::new("tx-a-1"),
        payer: Some(PAYER.to_owned()),
    };
    let ledger = Arc::clone(&world.ledger);
    world
        .runtime
        .block_on(async move { ledger.record_broadcast(&lease, &broadcast).await })
        .unwrap();
    let response = world.settle(&request("a", valid(60)).unwrap(), 10).unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-a-1");
    assert_eq!(
        world.mechanism.sent("a"),
        0,
        "the pending transaction is observed, not broadcast again"
    );
}

#[test]
fn rule_1_the_ledger_fails_closed() {
    let world = World::new(&[], &[0]);
    let fault = world
        .settle(&request("a", valid(60)).unwrap(), 10)
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Ledger);
    assert_eq!(
        world.mechanism.sent("a"),
        0,
        "no broadcast without the ledger"
    );
}

/// req: CORE-127
#[test]
fn rule_2_the_reservation_lives_as_long_as_the_payment() {
    let world = World::new(&[], &[]);
    world
        .settle(&request("long", valid(300)).unwrap(), 10)
        .unwrap();
    world
        .settle(&request("short", valid(5)).unwrap(), 10)
        .unwrap();
    let ttls: Vec<Duration> = world
        .events(|e| matches!(e, Event::Reserve { .. }))
        .into_iter()
        .map(|(_, e)| match e {
            Event::Reserve { ttl, .. } => ttl,
            _ => Duration::ZERO,
        })
        .collect();
    assert_eq!(
        ttls,
        [Duration::from_secs(300), Duration::from_secs(10)],
        "max(validity window, deadline) from now"
    );
}

#[test]
fn rule_3_the_deadline_bounds_a_hanging_observation() {
    let world = World::new(&[("a", send(&[ObserveStep::Hang]))], &[]);
    let response = world.settle(&request("a", valid(60)).unwrap(), 10).unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_eq!(
        world.clock.now(),
        valid(10),
        "answered exactly at the deadline"
    );
}

fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn rule_3_dropping_the_caller_never_cancels_between_broadcast_and_record() {
    let mut checked = 0;
    for drop_after in 0..40 {
        let steps = [
            ObserveStep::NotYet,
            ObserveStep::NotYet,
            ObserveStep::NotYet,
            ObserveStep::Confirmed,
        ];
        let world = World::new(&[("a", send(&steps))], &[]);
        let mechanism: Arc<dyn FacilitatorMechanism> =
            Arc::<FakeMechanism>::clone(&world.mechanism);
        let job = SettleJob {
            request: request("a", valid(60)).unwrap(),
            mechanism,
            ledger: Arc::clone(&world.ledger),
            clock: Arc::<ManualClock>::clone(&world.clock),
            sleeper: Arc::<ManualClock>::clone(&world.clock),
            deadline: valid(10),
            backoff: BACKOFF,
        };
        let mut handle = Box::pin(spawn_settle(world.runtime.as_ref(), job));
        let mut finished = false;
        for _ in 0..drop_after {
            if !world.runtime.step() {
                world.clock.advance(Duration::from_secs(1));
            }
            if poll_once(handle.as_mut()).is_ready() {
                finished = true;
                break;
            }
        }
        drop(handle);
        world.runtime.run_until_idle();
        assert_eq!(
            world.mechanism.sent("a"),
            1,
            "drop after {drop_after}: exactly one broadcast"
        );
        let recorded = world.events(|e| matches!(e, Event::RecordBroadcast { result: Ok(()), .. }));
        assert_eq!(
            recorded.len(),
            1,
            "drop after {drop_after}: the broadcast was recorded"
        );
        assert!(
            matches!(world.reserve("a"), Reservation::Settled(_)),
            "drop after {drop_after}: the outcome was stored"
        );
        checked += usize::from(!finished);
    }
    println!("handle dropped before the result at {checked} points");
    assert!(
        checked >= 12,
        "the handle was dropped at only {checked} await points before the result"
    );
}

#[test]
fn rule_3_why_settlement_is_spawned_dropping_the_driver_itself_strands_the_key() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let (mechanism, ledger, clock) = (
        Arc::clone(&world.mechanism),
        Arc::clone(&world.ledger),
        Arc::clone(&world.clock),
    );
    {
        let mut driver = pin!(settle(
            &paid,
            mechanism.settlement(),
            ledger.as_ref(),
            clock.as_ref(),
            clock.as_ref(),
            valid(10),
            BACKOFF
        ));
        while world
            .events(|e| matches!(e, Event::Broadcast { .. }))
            .is_empty()
        {
            assert!(poll_once(driver.as_mut()).is_pending());
        }
    }
    assert_eq!(world.mechanism.sent("a"), 1);
    assert!(
        matches!(world.reserve("a"), Reservation::InFlight),
        "the broadcast was never recorded"
    );
}

/// req: CORE-121
/// req: CORE-123
#[test]
fn rule_4_observes_with_bounded_backoff_then_answers_pending() {
    let steps = [
        ObserveStep::NotYet,
        ObserveStep::Fault,
        ObserveStep::NotYet,
        ObserveStep::NotYet,
        ObserveStep::Confirmed,
    ];
    let world = World::new(&[("a", send(&steps))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let pending = world.settle(&paid, 10).unwrap();
    assert!(!pending.success);
    assert_eq!(pending.error_reason.as_deref(), Some("settlement_pending"));
    assert_eq!(
        pending.transaction, "tx-a-1",
        "pending carries the broadcast transaction"
    );
    assert_eq!(pending.network.as_str(), "fake:1");
    let times: Vec<u64> = world
        .events(|e| matches!(e, Event::Observe { .. }))
        .iter()
        .map(|(t, _)| t.as_secs() - T0.as_secs())
        .collect();
    assert_eq!(
        times,
        [0, 1, 3, 7],
        "delays 1, 2, 4 s, capped at 4 s, until the 10 s deadline"
    );
    assert!(
        matches!(world.reserve("a"), Reservation::Pending { .. }),
        "the pending record is kept"
    );
    let reconciled = world.settle(&paid, 10).unwrap();
    assert!(reconciled.success);
    assert_eq!(reconciled.transaction, "tx-a-1");
    assert_eq!(world.mechanism.sent("a"), 1);
}

#[test]
fn rule_4_a_failed_transaction_is_final() {
    let world = World::new(&[("a", send(&[ObserveStep::Failed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let failed = world.settle(&paid, 10).unwrap();
    assert_eq!(
        failed.error_reason.as_deref(),
        Some("invalid_transaction_state")
    );
    assert_eq!(
        failed.transaction, "tx-a-1",
        "a failed transaction is still named"
    );
    assert_eq!(failed.payer.as_deref(), Some(PAYER));
    assert_eq!(
        world.settle(&paid, 10).unwrap(),
        failed,
        "the failure is replayed"
    );
}

#[test]
fn rule_5_release_only_when_nothing_was_broadcast() {
    let world = World::new(
        &[
            ("rejected", ChainScript::Reject),
            ("unknown", ChainScript::Fault),
        ],
        &[],
    );
    let rejected = request("rejected", valid(60)).unwrap();
    let response = world.settle(&rejected, 10).unwrap();
    assert_eq!(response.error_reason.as_deref(), Some("insufficient_funds"));
    assert!(
        matches!(world.reserve("rejected"), Reservation::Acquired(_)),
        "a rejection frees the key"
    );

    let unknown = request("unknown", valid(60)).unwrap();
    assert_eq!(
        world.settle(&unknown, 10).unwrap_err().kind(),
        FaultKind::Network
    );
    let releases = world.events(
        |e| matches!(e, Event::Release { lease, .. } if lease.key().as_str() == "fake:unknown"),
    );
    assert!(
        releases.is_empty(),
        "an unknown broadcast state is never released"
    );
    let retry = world.settle(&unknown, 10).unwrap();
    assert_eq!(
        retry.error_reason.as_deref(),
        Some("duplicate_settlement"),
        "the key stays reserved until its TTL"
    );
    world.clock.advance(Duration::from_secs(61));
    let late = world.settle(&unknown, 10).unwrap();
    assert_eq!(
        late.error_reason.as_deref(),
        Some("invalid_exact_evm_payload_authorization_valid_before"),
        "after the window the chain refuses"
    );
}
