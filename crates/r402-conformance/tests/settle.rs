//! The settlement state machine, rules 1–5 of architecture §4.6, the
//! write-ahead ordering of record and send, and the `settlement_pending`
//! semantics of core specification §9.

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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::settle::{Backoff, SettleJob, settle, spawn_settle};
use r402_core::settlement::{
    ClaimantKey, Completion, Observation, Prepare, Prepared, Reservation, SettleContext,
    Settlement, SettlementKey, SettlementLedger,
};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{PaymentRequest, SettleResponse};
use r402_testkit::fake::{
    ChainScript, FakeMechanism, InstrumentedLedger, InstrumentedSettlement, ObserveStep, PAYER,
    PrepareStep, SubmitStep, request, request_with_settle_amount,
};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use r402_testkit::trace::{Event, Trace};
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Level, Metadata, span};

const T0: UnixTime = UnixTime::from_secs(1_000);
const BACKOFF: Backoff = Backoff {
    initial: Duration::from_secs(1),
    max: Duration::from_secs(4),
};

struct World {
    clock: Arc<ManualClock>,
    runtime: Arc<ManualRuntime>,
    trace: Arc<Trace>,
    chain: Arc<FakeMechanism>,
    settlement: Arc<InstrumentedSettlement<FakeMechanism>>,
    ledger: Arc<dyn SettlementLedger>,
}

impl World {
    fn new(scripts: &[(&str, ChainScript)], ledger_faults: &[usize]) -> Self {
        Self::with_capacity(scripts, ledger_faults, 64)
    }

    fn with_capacity(
        scripts: &[(&str, ChainScript)],
        ledger_faults: &[usize],
        capacity: usize,
    ) -> Self {
        let clock = Arc::new(ManualClock::new(T0));
        let trace_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        let trace = Trace::new(trace_clock);
        let scripts: BTreeMap<String, ChainScript> = scripts
            .iter()
            .map(|(n, s)| ((*n).to_owned(), s.clone()))
            .collect();
        let chain = Arc::new(FakeMechanism::new(scripts).unwrap());
        let settlement = Arc::new(InstrumentedSettlement::new(
            Arc::clone(&chain),
            Arc::clone(&trace),
        ));
        let ledger_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        let inner: Arc<dyn SettlementLedger> = Arc::new(MemoryLedger::new(capacity, ledger_clock));
        let faults: BTreeSet<usize> = ledger_faults.iter().copied().collect();
        let ledger: Arc<dyn SettlementLedger> =
            Arc::new(InstrumentedLedger::new(inner, Arc::clone(&trace), faults));
        Self {
            runtime: ManualRuntime::new(Arc::clone(&clock)),
            clock,
            trace,
            chain,
            settlement,
            ledger,
        }
    }

    fn settle(
        &self,
        request: &PaymentRequest,
        claimant: Option<&ClaimantKey>,
        deadline_in: u64,
    ) -> Result<SettleResponse, Fault> {
        let (request, claimant, settlement, ledger, clock) = (
            request.clone(),
            claimant.cloned(),
            Arc::clone(&self.settlement),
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
                claimant.as_ref(),
                settlement.as_ref(),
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
        self.reserve_claimed(key, None)
    }

    fn reserve_claimed(&self, key: &str, claimant: Option<&ClaimantKey>) -> Reservation {
        let (ledger, key, claimant) = (
            Arc::clone(&self.ledger),
            SettlementKey::new(format!("fake:{key}")),
            claimant.cloned(),
        );
        self.runtime
            .block_on(async move {
                ledger
                    .reserve(&key, claimant.as_ref(), Duration::from_secs(60))
                    .await
            })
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

    fn prepared(&self, nonce: &str) -> u32 {
        self.chain.prepared(nonce)
    }

    fn landed(&self, nonce: &str) -> u32 {
        self.chain.landed(nonce)
    }

    /// A bare driver future of one settle, for the drop tests.
    fn driver(
        &self,
        request: &PaymentRequest,
        claimant: Option<ClaimantKey>,
        deadline: UnixTime,
    ) -> impl Future<Output = Result<SettleResponse, Fault>> + use<> {
        let (request, settlement, ledger, clock) = (
            request.clone(),
            Arc::clone(&self.settlement),
            Arc::clone(&self.ledger),
            Arc::clone(&self.clock),
        );
        async move {
            settle(
                &request,
                claimant.as_ref(),
                settlement.as_ref(),
                ledger.as_ref(),
                clock.as_ref(),
                clock.as_ref(),
                deadline,
                BACKOFF,
            )
            .await
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedEvent {
    level: Level,
    fields: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct EventCapture {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl EventCapture {
    fn events(&self) -> Vec<CapturedEvent> {
        self.events.lock().unwrap().clone()
    }
}

struct FieldVisitor<'a> {
    fields: &'a mut BTreeMap<String, String>,
}

impl Visit for FieldVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields
            .insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl tracing::Subscriber for EventCapture {
    fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::always()
    }

    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = BTreeMap::new();
        let mut visitor = FieldVisitor {
            fields: &mut fields,
        };
        event.record(&mut visitor);
        self.events.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            fields,
        });
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

fn key(value: &str) -> ClaimantKey {
    ClaimantKey::new(value).unwrap()
}

const fn valid(secs: u64) -> UnixTime {
    T0.saturating_add(Duration::from_secs(secs))
}

fn send(steps: &[ObserveStep]) -> ChainScript {
    ChainScript::send(steps)
}

fn script(prepare: PrepareStep, submit: &[SubmitStep], observe: &[ObserveStep]) -> ChainScript {
    ChainScript {
        prepare,
        submit: submit.to_vec(),
        observe: observe.to_vec(),
    }
}

fn settle_amount_request(nonce: &str, amount: u64) -> PaymentRequest {
    request_with_settle_amount(nonce, valid(60), Amount::from(amount)).unwrap()
}

fn assert_no_charge(response: &SettleResponse) {
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "", "no transaction exists");
    assert_eq!(
        response.amount,
        Some(Amount::from(0_u64)),
        "the charge is zero"
    );
    assert_eq!(response.payer.as_deref(), Some(PAYER), "the payer is kept");
}

#[test]
fn no_charge_zero_then_nonzero_settles_the_same_key_once() {
    let world = World::new(&[], &[]);
    let zero = settle_amount_request("a", 0);
    let no_charge = world.settle(&zero, None, 10).unwrap();
    assert_no_charge(&no_charge);
    assert_eq!(world.prepared("a"), 0, "a zero charge signs nothing");
    assert_eq!(world.landed("a"), 0, "a zero charge sends nothing");

    let nonzero = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
    assert!(nonzero.success, "{nonzero:?}");
    assert_eq!(nonzero.transaction, "tx-a-1");
    assert_eq!(world.prepared("a"), 1, "the key is free after no charge");
    assert_eq!(world.landed("a"), 1, "the nonzero payment lands once");
    let submits = world.events(|event| matches!(event, Event::Submit { .. }));
    assert_eq!(submits.len(), 1, "exactly one transaction was sent");
}

#[test]
fn no_charge_after_a_confirmed_nonzero_replays_the_claimants_stored_success() {
    let world = World::new(&[], &[]);
    let claimant = key("A");
    let paid = request("a", valid(60)).unwrap();
    let first = world.settle(&paid, Some(&claimant), 10).unwrap();
    assert!(first.success, "{first:?}");

    let zero = settle_amount_request("a", 0);
    let replay = world.settle(&zero, Some(&claimant), 10).unwrap();
    assert_eq!(replay, first, "the reservation step answers before prepare");
    let foreign = world.settle(&zero, Some(&key("B")), 10).unwrap();
    assert_duplicate(&foreign, "tx-a-1");
    assert_eq!(world.prepared("a"), 1, "no second transaction is prepared");
    assert_eq!(world.landed("a"), 1);
}

#[test]
fn no_charge_while_a_nonzero_settle_is_in_flight_gets_duplicate_and_sends_nothing() {
    let world = World::new(&[], &[]);
    let paid = request("a", valid(60)).unwrap();
    let mut driver = pin!(world.driver(&paid, None, valid(10)));
    while world
        .events(|event| matches!(event, Event::Reserve { .. }))
        .is_empty()
    {
        assert!(poll_once(driver.as_mut()).is_pending());
    }
    assert!(
        matches!(world.reserve("a"), Reservation::InFlight),
        "the nonzero settle holds the reservation before prepare"
    );

    let zero = settle_amount_request("a", 0);
    let response = world.settle(&zero, None, 10).unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    assert_eq!(
        response.transaction, "",
        "the duplicate has no transaction yet"
    );
    assert_eq!(world.prepared("a"), 0, "neither settle prepared yet");
    assert_eq!(world.landed("a"), 0, "nothing was sent");

    let first = loop {
        if let Poll::Ready(result) = poll_once(driver.as_mut()) {
            break result.unwrap();
        }
    };
    assert!(first.success, "{first:?}");
    assert_eq!(first.transaction, "tx-a-1");
    assert_eq!(world.prepared("a"), 1, "only the nonzero payment prepared");
    assert_eq!(world.landed("a"), 1, "only the nonzero payment was sent");
}

#[test]
fn no_charge_leaves_no_ledger_record_and_frees_the_key() {
    let world = World::new(&[], &[]);
    let response = world
        .settle(&settle_amount_request("a", 0), None, 10)
        .unwrap();
    assert_no_charge(&response);
    let ledger = Arc::clone(&world.ledger);
    let stats = world
        .runtime
        .block_on(async move { ledger.stats().await })
        .unwrap();
    assert_eq!(
        (
            stats.reserved,
            stats.pending,
            stats.settled,
            stats.oldest_pending
        ),
        (0, 0, 0, None)
    );
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "the key is free immediately afterwards"
    );
    assert_eq!(world.prepared("a"), 0);
    assert_eq!(world.landed("a"), 0);
}

/// req: CORE-124
#[test]
fn rule_1_a_settled_payment_is_replayed() {
    let world = World::new(&[], &[]);
    let paid = request("a", valid(60)).unwrap();
    let claimant = key("A");
    let first = world.settle(&paid, Some(&claimant), 10).unwrap();
    let second = world.settle(&paid, Some(&claimant), 10).unwrap();
    assert!(first.success);
    assert_eq!(first, second, "the stored outcome is replayed");
    assert_eq!(world.landed("a"), 1, "never sent twice");
}

#[test]
fn rule_1_a_settle_in_flight_gets_duplicate_settlement() {
    let world = World::new(&[], &[]);
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "another process holds the key"
    );
    let response = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    assert_eq!(response.transaction, "");
    assert_eq!(world.prepared("a"), 0);
}

/// req: CORE-122
#[test]
fn rule_1_a_pending_payment_is_reconciled_not_rebroadcast() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let Reservation::Acquired(lease) = world.reserve("a") else {
        panic!("key not free")
    };
    let (settlement, ledger) = (Arc::clone(&world.settlement), Arc::clone(&world.ledger));
    let ctx = SettleContext {
        now: T0,
        deadline: valid(10),
    };
    let prepared = world.runtime.block_on({
        let (settlement, paid) = (Arc::clone(&settlement), paid.clone());
        async move {
            let prepare = settlement
                .prepare(&paid, &ctx)
                .await
                .unwrap()
                .unwrap_or_else(|rejection| panic!("prepare rejected: {rejection:?}"));
            let Prepare::Transaction(prepared) = prepare else {
                panic!("the nonzero fake payment prepares a transaction")
            };
            settlement.submit(&prepared, &ctx).await.unwrap().unwrap();
            prepared
        }
    });
    // Another process signed and sent the transaction, recorded it and
    // died; its broadcast is `tx-a-1` and the chain accepted it.
    assert_eq!(prepared.broadcast().tx.as_str(), "tx-a-1");
    world
        .runtime
        .block_on(async move { ledger.record_broadcast(&lease, prepared.broadcast()).await })
        .unwrap();
    let response = world.settle(&paid, None, 10).unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-a-1");
    assert_eq!(
        world.prepared("a"),
        1,
        "the pending transaction is observed, not prepared again"
    );
}

#[test]
fn rule_1_the_ledger_fails_closed() {
    let world = World::new(&[], &[0]);
    let fault = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Ledger);
    assert_eq!(
        world.prepared("a"),
        0,
        "nothing is prepared without the ledger"
    );
}

#[test]
fn rule_1_a_full_ledger_is_a_distinct_fault() {
    let world = World::with_capacity(&[], &[], 1);
    world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
    let fault = world
        .settle(&request("b", valid(60)).unwrap(), None, 10)
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::LedgerFull);
    assert_eq!(
        fault.to_string(),
        "ledger full: no new settlement until reservations expire"
    );
    assert_eq!(world.prepared("b"), 0, "a full ledger prepares nothing");
}

/// req: CORE-127
#[test]
fn rule_2_the_reservation_lives_as_long_as_the_payment() {
    let world = World::new(&[], &[]);
    world
        .settle(&request("long", valid(300)).unwrap(), None, 10)
        .unwrap();
    world
        .settle(&request("short", valid(5)).unwrap(), None, 10)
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
    let response = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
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
fn rule_3_dropping_the_caller_never_cancels_between_record_and_submit() {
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
            Arc::<InstrumentedSettlement<FakeMechanism>>::clone(&world.settlement);
        let job = SettleJob {
            request: request("a", valid(60)).unwrap(),
            claimant: None,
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
            world.landed("a"),
            1,
            "drop after {drop_after}: exactly one transaction landed"
        );
        let recorded = world.events(|e| matches!(e, Event::RecordBroadcast { result: Ok(()), .. }));
        assert_eq!(
            recorded.len(),
            1,
            "drop after {drop_after}: the transaction was recorded before the send"
        );
        assert!(
            matches!(world.reserve("a"), Reservation::Settled { .. }),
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
    {
        let mut driver = pin!(world.driver(&paid, None, valid(10)));
        while world
            .events(|e| matches!(e, Event::Prepare { .. }))
            .is_empty()
        {
            assert!(poll_once(driver.as_mut()).is_pending());
        }
    }
    assert_eq!(world.landed("a"), 0, "nothing was sent yet");
    assert!(
        matches!(world.reserve("a"), Reservation::InFlight),
        "the reservation is stranded until its TTL"
    );
    assert!(
        world
            .events(|e| matches!(e, Event::RecordBroadcast { .. }))
            .is_empty(),
        "the transaction was never recorded"
    );
}

/// A settlement whose observations never answer on their own: every poll
/// advances the clock and immediately re-wakes itself, so the deadline
/// timer only fires if the driver does not starve it.
struct BusyObservation {
    inner: Arc<FakeMechanism>,
    clock: Arc<ManualClock>,
    polls: Arc<AtomicUsize>,
}

impl Settlement for BusyObservation {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        self.inner.key(request)
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        self.inner.valid_until(request)
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        self.inner.prepare(request, ctx)
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        self.inner.submit(prepared, ctx)
    }

    fn observe<'a>(
        &'a self,
        _tx: &'a r402_core::settlement::Broadcast,
        _request: &'a PaymentRequest,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        let (clock, polls) = (Arc::clone(&self.clock), Arc::clone(&self.polls));
        Box::pin(std::future::poll_fn(move |cx| {
            if polls.fetch_add(1, Ordering::SeqCst) > 1000 {
                return Poll::Ready(Ok(Observation::Confirmed { amount: None }));
            }
            clock.advance(Duration::from_secs(1));
            cx.waker().wake_by_ref();
            Poll::Pending
        }))
    }
}

#[test]
fn rule_3_a_ready_timer_is_not_starved_by_a_busy_observation() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let polls = Arc::new(AtomicUsize::new(0));
    let busy = BusyObservation {
        inner: Arc::clone(&world.chain),
        clock: Arc::clone(&world.clock),
        polls: Arc::clone(&polls),
    };
    let paid = request("a", valid(60)).unwrap();
    let (ledger, clock) = (Arc::clone(&world.ledger), Arc::clone(&world.clock));
    let response = world.runtime.block_on(async move {
        settle(
            &paid,
            None,
            &busy,
            ledger.as_ref(),
            clock.as_ref(),
            clock.as_ref(),
            valid(10),
            BACKOFF,
        )
        .await
    });
    let response = response.unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some("settlement_pending"),
        "the deadline won against the busy observation: {response:?}"
    );
    let count = polls.load(Ordering::SeqCst);
    assert!(
        count <= 20,
        "the busy observation was polled {count} times, the timer was starved"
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
    let pending = world.settle(&paid, None, 10).unwrap();
    assert!(!pending.success);
    assert_eq!(pending.error_reason.as_deref(), Some("settlement_pending"));
    assert_eq!(
        pending.transaction, "tx-a-1",
        "pending carries the recorded transaction"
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
    let reconciled = world.settle(&paid, None, 10).unwrap();
    assert!(reconciled.success);
    assert_eq!(reconciled.transaction, "tx-a-1");
    assert_eq!(world.prepared("a"), 1);
}

#[test]
fn rule_4_a_failed_transaction_is_final() {
    let world = World::new(&[("a", send(&[ObserveStep::Failed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let failed = world.settle(&paid, None, 10).unwrap();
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
        world.settle(&paid, None, 10).unwrap(),
        failed,
        "the failure is replayed"
    );
}

#[test]
fn rule_5_a_prepare_rejection_releases_the_key() {
    let world = World::new(&[("a", script(PrepareStep::Reject, &[], &[]))], &[]);
    let response = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
    assert_eq!(response.error_reason.as_deref(), Some("insufficient_funds"));
    assert_eq!(response.transaction, "");
    assert!(
        world
            .events(|e| matches!(e, Event::RecordBroadcast { .. }))
            .is_empty(),
        "a rejected prepare records nothing"
    );
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "a prepare rejection frees the key"
    );
    assert_eq!(world.landed("a"), 0);
}

#[test]
fn rule_5_a_prepare_fault_releases_the_key() {
    let world = World::new(&[("a", script(PrepareStep::Fault, &[], &[]))], &[]);
    let fault = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Network);
    let releases = world.events(|e| matches!(e, Event::Release { result: Ok(()), .. }));
    assert_eq!(releases.len(), 1, "the failed prepare released the key");
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "a prepare fault frees the key: nothing can land"
    );
}

#[test]
fn rule_5_a_failed_record_sends_nothing() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[1]);
    let fault = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap_err();
    assert_eq!(fault.kind(), FaultKind::Ledger);
    assert!(
        world
            .events(|e| matches!(e, Event::Submit { .. }))
            .is_empty(),
        "nothing is submitted without the write-ahead record"
    );
    let releases = world.events(|e| matches!(e, Event::Release { result: Ok(()), .. }));
    assert_eq!(releases.len(), 1, "the unrecorded reservation was released");
    assert!(
        matches!(world.reserve("a"), Reservation::Acquired(_)),
        "a failed record frees the key"
    );
    assert_eq!(world.landed("a"), 0);
}

#[test]
fn rule_5_a_submit_rejection_releases_the_record_for_a_retry() {
    let world = World::new(
        &[(
            "a",
            script(
                PrepareStep::Sign,
                &[SubmitStep::Reject, SubmitStep::Accept],
                &[ObserveStep::Confirmed],
            ),
        )],
        &[],
    );
    let paid = request("a", valid(60)).unwrap();
    let rejected = world.settle(&paid, None, 10).unwrap();
    assert_eq!(
        rejected.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );
    assert_eq!(rejected.transaction, "", "a rejected submit sends nothing");
    let recorded = world
        .events(|e| matches!(e, Event::RecordBroadcast { result: Ok(()), .. }))
        .len();
    let released = world
        .events(|e| matches!(e, Event::Release { result: Ok(()), .. }))
        .len();
    assert_eq!((recorded, released), (1, 1), "recorded, then released");
    let order: Vec<&str> = world
        .events(|e| {
            matches!(e, Event::RecordBroadcast { result: Ok(()), .. })
                || matches!(e, Event::Release { result: Ok(()), .. })
        })
        .iter()
        .map(|(_, e)| match e {
            Event::RecordBroadcast { .. } => "record",
            _ => "release",
        })
        .collect();
    assert_eq!(order, ["record", "release"]);
    let settled = world.settle(&paid, None, 10).unwrap();
    assert!(settled.success, "{settled:?}");
    assert_eq!(settled.transaction, "tx-a-2", "the retry prepared anew");
    assert_eq!(world.landed("a"), 1, "only the retry landed");
}

#[test]
fn ledger_write_failures_are_logged_without_changing_the_answer() {
    let capture = EventCapture::default();
    tracing::subscriber::set_global_default(capture.clone())
        .unwrap_or_else(|_| panic!("a global tracing subscriber is already installed"));

    let world = World::new(&[("log", send(&[ObserveStep::Confirmed]))], &[2]);
    let claimant = key("A");
    let response = world
        .settle(&request("log", valid(60)).unwrap(), Some(&claimant), 10)
        .unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-log-1");

    let release_world = World::new(
        &[("log", script(PrepareStep::Sign, &[SubmitStep::Reject], &[]))],
        &[2],
    );
    let rejected = release_world
        .settle(&request("log", valid(60)).unwrap(), None, 10)
        .unwrap();
    assert_eq!(
        rejected.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );

    let events = capture
        .events()
        .into_iter()
        .filter(|event| event.fields.get("key").map(String::as_str) == Some("fake:log"))
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 2, "{events:?}");
    for event in &events {
        assert_eq!(event.level, Level::ERROR);
        assert_eq!(
            event.fields.get("key").map(String::as_str),
            Some("fake:log")
        );
        assert_eq!(
            event.fields.get("transaction").map(String::as_str),
            Some("tx-log-1")
        );
        assert_eq!(
            event.fields.get("error").map(String::as_str),
            Some("ledger unavailable: injected")
        );
    }
    assert_eq!(
        events
            .first()
            .and_then(|event| event.fields.get("message"))
            .map(String::as_str),
        Some("ledger failed to store a settlement outcome")
    );
    assert_eq!(
        events
            .get(1)
            .and_then(|event| event.fields.get("message"))
            .map(String::as_str),
        Some("ledger failed to release a reservation")
    );
}

#[test]
fn rule_5_a_submit_fault_that_landed_is_observed() {
    let world = World::new(
        &[(
            "a",
            script(
                PrepareStep::Sign,
                &[SubmitStep::FaultLanded],
                &[ObserveStep::Confirmed],
            ),
        )],
        &[],
    );
    let response = world
        .settle(&request("a", valid(60)).unwrap(), None, 10)
        .unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-a-1");
    assert!(
        world
            .events(|e| matches!(e, Event::Release { .. }))
            .is_empty(),
        "an unknown submit state is never released"
    );
}

#[test]
fn rule_5_a_submit_fault_that_did_not_land_stays_pending_until_expiry() {
    let world = World::new(
        &[(
            "a",
            script(PrepareStep::Sign, &[SubmitStep::FaultLost], &[]),
        )],
        &[],
    );
    let paid = request("a", valid(60)).unwrap();
    let pending = world.settle(&paid, None, 10).unwrap();
    assert_eq!(pending.error_reason.as_deref(), Some("settlement_pending"));
    assert_eq!(pending.transaction, "tx-a-1");
    let retry = world.settle(&paid, None, 10).unwrap();
    assert_eq!(retry.error_reason.as_deref(), Some("settlement_pending"));
    assert_eq!(retry.transaction, "tx-a-1");
    assert_eq!(
        world.prepared("a"),
        1,
        "the lost transaction is never repeated"
    );
    world.clock.advance(Duration::from_secs(61));
    let late = world.settle(&paid, None, 10).unwrap();
    assert_eq!(
        late.error_reason.as_deref(),
        Some("invalid_exact_evm_payload_authorization_valid_before"),
        "after the window the chain refuses"
    );
    assert_eq!(world.landed("a"), 0);
}

/// At stage 0 the defect trace was: the transaction is broadcast, the
/// process is killed before the record reaches the ledger, the key stays
/// `InFlight` until the validity window ends — the buyer paid and the
/// seller can never answer success, because repeating the send could pay
/// twice. Write-ahead reverses the order: the record lands in the ledger
/// before anything is sent, so a kill after the send leaves a pending
/// record the next call reconciles.
#[test]
fn write_ahead_a_process_killed_after_sending_still_settles() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    {
        let mut driver = pin!(world.driver(&paid, None, valid(10)));
        while world
            .events(|e| matches!(e, Event::Submit { .. }))
            .is_empty()
        {
            assert!(poll_once(driver.as_mut()).is_pending());
        }
    }
    assert_eq!(world.landed("a"), 1, "the transaction did leave");
    assert!(
        matches!(world.reserve("a"), Reservation::Pending { .. }),
        "the write-ahead record survives the kill"
    );
    let response = world.settle(&paid, None, 10).unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-a-1");
    assert_eq!(world.prepared("a"), 1);
    assert_eq!(world.landed("a"), 1);
}

#[test]
fn write_ahead_a_crash_between_record_and_submit_answers_pending_until_expiry() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    {
        let mut driver = pin!(world.driver(&paid, None, valid(10)));
        while world
            .events(|e| matches!(e, Event::RecordBroadcast { result: Ok(()), .. }))
            .is_empty()
        {
            assert!(poll_once(driver.as_mut()).is_pending());
        }
    }
    assert_eq!(world.landed("a"), 0, "the transaction was never sent");
    let pending = world.settle(&paid, None, 10).unwrap();
    assert_eq!(pending.error_reason.as_deref(), Some("settlement_pending"));
    assert_eq!(
        pending.transaction, "tx-a-1",
        "the recorded transaction is answered pending"
    );
    assert_eq!(world.landed("a"), 0);
    world.clock.advance(Duration::from_secs(61));
    let late = world.settle(&paid, None, 10).unwrap();
    assert_eq!(
        late.error_reason.as_deref(),
        Some("invalid_exact_evm_payload_authorization_valid_before"),
        "after the window the chain refuses"
    );
}

fn assert_duplicate(response: &SettleResponse, transaction: &str) {
    assert!(!response.success, "{response:?}");
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str()),
        "the refusal is the duplicate code"
    );
    assert_eq!(response.error_message, None, "diagnostics stay internal");
    assert_eq!(
        response.transaction, transaction,
        "the landed transaction is proof"
    );
    assert_eq!(
        response.payer.as_deref(),
        Some(PAYER),
        "the payer is replayed"
    );
    assert_eq!(
        response.network.as_str(),
        "fake:1",
        "the network is replayed"
    );
    assert_eq!(response.amount, None, "the fake mechanism has no amount");
    assert_eq!(response.extensions, None, "no extension data is present");
    assert_eq!(response.extra, None, "no mechanism extra is present");
}

fn unconfirmed_script(not_yet: usize) -> ChainScript {
    let mut observe = vec![ObserveStep::NotYet; not_yet];
    observe.push(ObserveStep::Confirmed);
    send(&observe)
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_1_a_claimant_key_is_bounded_visible_ascii() {
    assert!(ClaimantKey::new("").is_err());
    assert!(ClaimantKey::new("a".repeat(128)).is_ok());
    assert!(ClaimantKey::new("a".repeat(129)).is_err());
    assert!(ClaimantKey::from_header(b"a b").is_err());
    assert!(ClaimantKey::from_header(b"a\x7f").is_err());
    assert!(ClaimantKey::from_header(b"\x80").is_err());
    assert!(ClaimantKey::from_header(b"\x21").is_ok());
    assert!(ClaimantKey::from_header(b"~").is_ok());
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_2_the_first_reservation_keeps_its_claimant() {
    let world = World::new(&[("a", unconfirmed_script(4))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let a = key("A");
    let b = key("B");
    let pending = world.settle(&paid, Some(&a), 2).unwrap();
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    let foreign = world.settle(&paid, Some(&b), 10).unwrap();
    assert_duplicate(&foreign, "tx-a-1");
    let replay = world.settle(&paid, Some(&a), 10).unwrap();
    assert!(replay.success, "{replay:?}");
    assert_eq!(replay.transaction, "tx-a-1");
    assert!(
        matches!(
            world.reserve("a"),
            Reservation::Settled {
                claimant: Some(stored),
                ..
            } if stored == a
        ),
        "the ledger still reports the first claimant"
    );
    assert_eq!(world.landed("a"), 1);
}

/// req: SCHEME-EXACT-023
/// req: SCHEME-EXACT-024
/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_3_only_the_claimant_receives_success() {
    let world = World::new(&[], &[]);
    let paid = request("a", valid(60)).unwrap();
    let a = key("A");
    let b = key("B");
    let first = world.settle(&paid, Some(&a), 10).unwrap();
    assert!(first.success, "{first:?}");
    let again = world.settle(&paid, Some(&a), 10).unwrap();
    assert_eq!(again, first, "the claimant's stored success is replayed");
    let foreign = world.settle(&paid, Some(&b), 10).unwrap();
    assert_duplicate(&foreign, "tx-a-1");
    let keyless = world.settle(&paid, None, 10).unwrap();
    assert_duplicate(&keyless, "tx-a-1");
    assert_eq!(world.landed("a"), 1);
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_3_a_non_claimant_sees_duplicate_while_pending() {
    let world = World::new(&[("a", unconfirmed_script(4))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let a = key("A");
    let b = key("B");
    let pending = world.settle(&paid, Some(&a), 2).unwrap();
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    let unknown = world.settle(&paid, Some(&b), 2).unwrap();
    assert_duplicate(&unknown, "tx-a-1");
    let reconciled = world.settle(&paid, Some(&b), 10).unwrap();
    assert_duplicate(&reconciled, "tx-a-1");
    assert!(
        matches!(world.reserve("a"), Reservation::Settled { .. }),
        "the foreign reconcile completed the record"
    );
    let replay = world.settle(&paid, Some(&a), 10).unwrap();
    assert!(replay.success, "{replay:?}");
    assert_eq!(replay.transaction, "tx-a-1");
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_3_the_claimant_reconciles_after_a_crash() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let claimant = key("A");
    {
        let mut driver = pin!(world.driver(&paid, Some(claimant.clone()), valid(10)));
        while world
            .events(|e| matches!(e, Event::Submit { .. }))
            .is_empty()
        {
            assert!(poll_once(driver.as_mut()).is_pending());
        }
    }
    assert!(
        matches!(world.reserve("a"), Reservation::Pending { .. }),
        "the crash left the recorded transaction pending"
    );
    let response = world.settle(&paid, Some(&claimant), 10).unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-a-1");
    assert_eq!(world.prepared("a"), 1);
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_4_a_keyless_payment_succeeds_exactly_once() {
    let world = World::new(&[], &[]);
    let paid = request("a", valid(60)).unwrap();
    let first = world.settle(&paid, None, 10).unwrap();
    assert!(first.success, "{first:?}");
    let keyless = world.settle(&paid, None, 10).unwrap();
    assert_duplicate(&keyless, "tx-a-1");
    let keyed = world.settle(&paid, Some(&key("A")), 10).unwrap();
    assert_duplicate(&keyed, "tx-a-1");
    assert_eq!(world.landed("a"), 1);
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_4_the_transition_maker_wins_a_keyless_reconcile() {
    let world = World::new(&[("a", unconfirmed_script(2))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let pending = world.settle(&paid, None, 2).unwrap();
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    let winner = world.settle(&paid, None, 10).unwrap();
    assert!(winner.success, "{winner:?}");
    let loser = world.settle(&paid, None, 10).unwrap();
    assert_duplicate(&loser, "tx-a-1");
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_4_a_keyless_holder_that_loses_the_transition_gets_duplicate() {
    let world = World::new(
        &[(
            "a",
            send(&[
                ObserveStep::NotYet,
                ObserveStep::Confirmed,
                ObserveStep::Confirmed,
            ]),
        )],
        &[],
    );
    let paid = request("a", valid(60)).unwrap();
    let mechanism: Arc<dyn FacilitatorMechanism> =
        Arc::<InstrumentedSettlement<FakeMechanism>>::clone(&world.settlement);
    let job = SettleJob {
        request: paid.clone(),
        claimant: None,
        mechanism,
        ledger: Arc::clone(&world.ledger),
        clock: Arc::<ManualClock>::clone(&world.clock),
        sleeper: Arc::<ManualClock>::clone(&world.clock),
        deadline: valid(30),
        backoff: BACKOFF,
    };
    let mut holder = pin!(spawn_settle(world.runtime.as_ref(), job));
    for _ in 0..20 {
        world.runtime.step();
        if world
            .events(|e| {
                matches!(
                    e,
                    Event::Observe {
                        result: Ok(Observation::NotYet),
                        ..
                    }
                )
            })
            .len()
            == 1
        {
            break;
        }
    }
    assert_eq!(
        world.events(|e| matches!(e, Event::Observe { .. })).len(),
        1,
        "the holder is asleep after its first NotYet observation"
    );

    let winner = world.settle(&paid, None, 10).unwrap();
    assert!(winner.success, "{winner:?}");

    let mut holder_answer = None;
    for _ in 0..40 {
        if let Poll::Ready(answer) = poll_once(holder.as_mut()) {
            holder_answer = Some(answer.unwrap());
            break;
        }
        if !world.runtime.step() {
            world.clock.advance(Duration::from_secs(1));
        }
    }
    let holder_answer = holder_answer.expect("the holder finishes");
    assert_duplicate(&holder_answer, "tx-a-1");
    assert_eq!(holder_answer.payer.as_deref(), Some(PAYER));
    assert_eq!(
        usize::from(winner.success) + usize::from(holder_answer.success),
        1,
        "exactly one keyless caller receives success"
    );
    assert_eq!(world.landed("a"), 1);

    let completions = world.events(|e| matches!(e, Event::Complete { .. }));
    assert_eq!(completions.len(), 2, "{completions:?}");
    assert!(matches!(
        completions.first().map(|(_, event)| event),
        Some(Event::Complete {
            result: Ok(Completion::Stored),
            ..
        })
    ));
    assert!(
        matches!(
            completions.get(1).map(|(_, event)| event),
            Some(Event::Complete {
                result: Ok(Completion::AlreadyStored),
                ..
            })
        ),
        "the holder completed second: {completions:?}"
    );
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_4_a_lost_keyless_outcome_write_answers_pending() {
    let world = World::new(&[("a", send(&[ObserveStep::Confirmed]))], &[2]);
    let paid = request("a", valid(60)).unwrap();
    let pending = world.settle(&paid, None, 10).unwrap();
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_eq!(pending.transaction, "tx-a-1");
    let winner = world.settle(&paid, None, 10).unwrap();
    assert!(winner.success, "{winner:?}");
    let loser = world.settle(&paid, None, 10).unwrap();
    assert_duplicate(&loser, "tx-a-1");
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_5_a_failed_outcome_is_replayed_to_every_caller() {
    let world = World::new(&[("a", send(&[ObserveStep::Failed]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let first = world.settle(&paid, Some(&key("A")), 10).unwrap();
    assert_eq!(
        first.error_reason.as_deref(),
        Some(ErrorCode::InvalidTransactionState.as_str())
    );
    let foreign = world.settle(&paid, Some(&key("B")), 10).unwrap();
    let keyless = world.settle(&paid, None, 10).unwrap();
    assert_eq!(foreign, first);
    assert_eq!(keyless, first);
}

/// req: SCHEME-EXACT-025
#[test]
fn claimant_rule_5_rejections_before_any_record_are_unchanged() {
    let world = World::new(&[("a", script(PrepareStep::Reject, &[], &[]))], &[]);
    let paid = request("a", valid(60)).unwrap();
    let keyed = world.settle(&paid, Some(&key("A")), 10).unwrap();
    let keyless = world.settle(&paid, None, 10).unwrap();
    assert_eq!(keyed, keyless);
    assert_eq!(
        keyed.error_reason.as_deref(),
        Some(ErrorCode::InsufficientFunds.as_str())
    );
    assert_eq!(keyed.transaction, "");

    let held = World::new(&[], &[]);
    let claimant = key("A");
    assert!(
        matches!(
            held.reserve_claimed("a", Some(&claimant)),
            Reservation::Acquired(_)
        ),
        "the claimant's own reservation is in flight"
    );
    let response = held
        .settle(&request("a", valid(60)).unwrap(), Some(&claimant), 10)
        .unwrap();
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    assert_eq!(response.transaction, "");
}
