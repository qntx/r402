//! The ledger conformance suite every [`SettlementLedger`] backend runs.
//!
//! Each case builds a fresh ledger with `make`, handing it a manual clock
//! the suite advances, and checks one rule of the ledger contract: atomic
//! reservation, the reconcile lease and the replay answers, the holder
//! releasing a record it is certain never landed, lease takeover after
//! expiry, release refused once the outcome is stored, and fail-closed
//! capacity.

use std::sync::Arc;
use std::time::Duration;

use r402_core::error::{ErrorCode, Rejection};
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};

use crate::time::ManualClock;

/// A failed case of the suite.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("ledger suite case `{case}` failed: {detail}")]
pub struct SuiteFailure {
    /// The case.
    pub case: &'static str,
    /// What was observed.
    pub detail: String,
}

struct Case<L> {
    name: &'static str,
    clock: Arc<ManualClock>,
    ledger: L,
}

impl<L: SettlementLedger> Case<L> {
    fn fail<T>(&self, detail: impl std::fmt::Debug) -> Result<T, SuiteFailure> {
        Err(SuiteFailure {
            case: self.name,
            detail: format!("{detail:?}"),
        })
    }

    fn expect(&self, condition: bool, detail: impl std::fmt::Debug) -> Result<(), SuiteFailure> {
        if condition { Ok(()) } else { self.fail(detail) }
    }

    async fn acquire(&self, key: &SettlementKey, ttl: u64) -> Result<Lease, SuiteFailure> {
        self.acquire_claimed(key, None, ttl).await
    }

    async fn acquire_claimed(
        &self,
        key: &SettlementKey,
        claimant: Option<&ClaimantKey>,
        ttl: u64,
    ) -> Result<Lease, SuiteFailure> {
        match self
            .ledger
            .reserve(key, claimant, Duration::from_secs(ttl))
            .await
        {
            Ok(Reservation::Acquired(lease)) => Ok(lease),
            other => self.fail(("expected Acquired", other)),
        }
    }

    fn claimant(&self, value: &str) -> Result<ClaimantKey, SuiteFailure> {
        match ClaimantKey::new(value) {
            Ok(key) => Ok(key),
            Err(error) => self.fail(error),
        }
    }

    fn broadcast(&self, tx: &str) -> Result<Broadcast, SuiteFailure> {
        match TxRef::new(tx) {
            Ok(tx) => Ok(Broadcast {
                context: None,
                tx,
                payer: Some("payer".to_owned()),
            }),
            Err(error) => self.fail(error),
        }
    }
}

fn key(name: &str) -> SettlementKey {
    SettlementKey::new(format!("suite:{name}"))
}

/// Runs every case against ledgers built by `make`; `capacity` is the
/// number of live keys the built ledger holds (the capacity case fills it).
///
/// # Errors
///
/// The first failing case.
pub async fn ledger_suite<L, F>(make: F, capacity: usize) -> Result<(), SuiteFailure>
where
    L: SettlementLedger,
    F: Fn(Arc<dyn Clock>) -> L + Send + Sync,
{
    let case = |name| {
        let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
        let ledger_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        Case {
            name,
            ledger: make(ledger_clock),
            clock,
        }
    };
    reserve_is_exclusive(case("reserve is exclusive")).await?;
    pending_is_reconciled(case("pending is reconciled")).await?;
    settled_is_replayed(case("settled is replayed")).await?;
    release_frees_before_broadcast(case("release frees before broadcast")).await?;
    holder_releases_a_pending_record(case("holder releases a pending record")).await?;
    release_refused_after_the_outcome(case("release refused after the outcome")).await?;
    expired_lease_is_lost(case("expired lease is lost")).await?;
    claimant_is_stored_with_the_first_reservation(case(
        "claimant is stored with the first reservation",
    ))
    .await?;
    a_released_key_forgets_its_claimant(case("a released key forgets its claimant")).await?;
    complete_reports_the_transition_once(case("complete reports the transition once")).await?;
    concurrent_completes_make_one_transition(case("concurrent completes make one transition"))
        .await?;
    pinned_broadcast(case("chain-bound reservations require final failure")).await?;
    capacity_fails_closed(case("capacity fails closed"), capacity).await?;
    stats_count_live_records_by_state(case("stats count live records by state")).await?;
    stats_report_the_oldest_pending(case("stats report the oldest pending")).await
}

async fn stats_count_live_records_by_state<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let empty = c.ledger.stats().await;
    c.expect(
        empty == Ok(LedgerStats::default()),
        ("empty ledger stats", &empty),
    )?;
    c.acquire(&key("a"), 60).await?;
    let pending = c.acquire(&key("b"), 300).await?;
    let sent = c.broadcast("tx-b")?;
    c.expect(
        c.ledger.record_broadcast(&pending, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    c.clock.advance(Duration::from_secs(30));
    let settled = c.acquire(&key("c"), 300).await?;
    let stored = c.broadcast("tx-c")?;
    c.expect(
        c.ledger.record_broadcast(&settled, &stored).await.is_ok(),
        "record_broadcast failed",
    )?;
    c.expect(
        c.ledger
            .complete(
                &settled,
                &SettledOutcome::Confirmed {
                    broadcast: stored,
                    amount: None,
                },
            )
            .await
            .is_ok(),
        "complete failed",
    )?;
    let one_each = LedgerStats {
        reserved: 1,
        pending: 1,
        settled: 1,
        oldest_pending: Some(Duration::from_secs(30)),
    };
    let stats = c.ledger.stats().await;
    c.expect(stats == Ok(one_each), ("one record per state", &stats))?;
    c.expect(
        c.ledger.record_broadcast(&pending, &sent).await.is_ok(),
        "repeated record_broadcast failed",
    )?;
    let repeated = c.ledger.stats().await;
    c.expect(
        repeated == Ok(one_each),
        ("a repeated record does not reset the age", &repeated),
    )?;
    c.clock.advance(Duration::from_secs(31));
    let expired = c.ledger.stats().await;
    c.expect(
        expired
            == Ok(LedgerStats {
                reserved: 0,
                oldest_pending: Some(Duration::from_secs(61)),
                ..one_each
            }),
        ("an expired reservation counts as absent", &expired),
    )?;
    c.expect(c.ledger.release(&pending).await.is_ok(), "release failed")?;
    let released = c.ledger.stats().await;
    c.expect(
        released
            == Ok(LedgerStats {
                reserved: 0,
                pending: 0,
                settled: 1,
                oldest_pending: None,
            }),
        ("a released record is no longer pending", &released),
    )
}

async fn stats_report_the_oldest_pending<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let first = c.acquire(&key("a"), 300).await?;
    c.expect(
        c.ledger
            .record_broadcast(&first, &c.broadcast("tx-a")?)
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    c.clock.advance(Duration::from_secs(10));
    let second = c.acquire(&key("b"), 300).await?;
    c.expect(
        c.ledger
            .record_broadcast(&second, &c.broadcast("tx-b")?)
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    c.clock.advance(Duration::from_secs(5));
    let third = c.acquire(&key("c"), 300).await?;
    c.expect(
        c.ledger
            .record_broadcast(&third, &c.broadcast("tx-c")?)
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    let stats = c.ledger.stats().await;
    c.expect(
        stats
            == Ok(LedgerStats {
                reserved: 0,
                pending: 3,
                settled: 0,
                oldest_pending: Some(Duration::from_secs(15)),
            }),
        ("the oldest pending record is the minimum", &stats),
    )
}

async fn reserve_is_exclusive<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let second = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        second == Ok(Reservation::InFlight),
        ("second reserve", &second),
    )?;
    let other = c.acquire(&key("b"), 60).await?;
    c.expect(lease.key() != other.key(), "distinct keys share a lease")
}

async fn pending_is_reconciled<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let sent = c.broadcast("tx-a")?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "repeated record_broadcast failed",
    )?;
    let other = c
        .ledger
        .record_broadcast(&lease, &c.broadcast("tx-b")?)
        .await;
    c.expect(
        other == Err(LedgerError::Conflict),
        ("second broadcast recorded", &other),
    )?;
    let reconcile = match c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await
    {
        Ok(Reservation::Pending {
            lease: reconcile,
            broadcast: found,
            ..
        }) => {
            c.expect(
                reconcile != lease && reconcile.key() == lease.key() && found == sent,
                ("pending answer", &reconcile, &found),
            )?;
            reconcile
        }
        unexpected => return c.fail(("expected Pending", unexpected)),
    };
    let record = c.ledger.record_broadcast(&reconcile, &sent).await;
    c.expect(
        record == Err(LedgerError::Conflict),
        ("reconcile lease recorded", &record),
    )?;
    let release = c.ledger.release(&reconcile).await;
    c.expect(
        release == Err(LedgerError::Conflict),
        ("reconcile lease released", &release),
    )?;
    let still = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        matches!(still, Ok(Reservation::Pending { .. })),
        ("state after refused reconcile calls", &still),
    )?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: sent,
        amount: None,
    };
    c.expect(
        c.ledger.complete(&reconcile, &outcome).await.is_ok(),
        "reconcile complete failed",
    )?;
    let settled = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        settled
            == Ok(Reservation::Settled {
                outcome,
                claimant: None,
            }),
        ("settled after reconcile complete", &settled),
    )
}

async fn settled_is_replayed<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: c.broadcast("tx-a")?,
        amount: None,
    };
    c.expect(
        c.ledger.complete(&lease, &outcome).await.is_ok(),
        "complete failed",
    )?;
    c.expect(
        c.ledger.complete(&lease, &outcome).await.is_ok(),
        "repeated complete failed",
    )?;
    let failed = SettledOutcome::Failed {
        finalized: false,
        broadcast: c.broadcast("tx-a")?,
        rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
    };
    let different = c.ledger.complete(&lease, &failed).await;
    c.expect(
        different == Err(LedgerError::Conflict),
        ("different outcome accepted", &different),
    )?;
    let replay = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        replay
            == Ok(Reservation::Settled {
                outcome,
                claimant: None,
            }),
        ("replay", &replay),
    )
}

async fn release_frees_before_broadcast<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    c.expect(c.ledger.release(&lease).await.is_ok(), "release failed")?;
    let empty = c.ledger.stats().await;
    c.expect(
        empty == Ok(LedgerStats::default()),
        ("released reservation leaves a ledger record", &empty),
    )?;
    let again = c.acquire(&key("a"), 60).await?;
    let stale = c.ledger.release(&lease).await;
    c.expect(
        stale == Err(LedgerError::LeaseLost),
        ("stale release", &stale),
    )?;
    c.expect(
        again != lease,
        "a new reservation reused the released lease",
    )
}

async fn holder_releases_a_pending_record<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    c.expect(
        c.ledger
            .record_broadcast(&lease, &c.broadcast("tx-a")?)
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    let reconcile = match c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await
    {
        Ok(Reservation::Pending {
            lease: reconcile, ..
        }) => reconcile,
        unexpected => return c.fail(("expected Pending", unexpected)),
    };
    c.expect(
        c.ledger.release(&lease).await.is_ok(),
        "the holder cannot release a record nothing sent",
    )?;
    let again = c.acquire(&key("a"), 60).await?;
    c.expect(
        again != lease && again != reconcile,
        "a new reservation reused a released lease",
    )?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: c.broadcast("tx-a")?,
        amount: None,
    };
    let stale = c.ledger.complete(&reconcile, &outcome).await;
    c.expect(
        stale == Err(LedgerError::LeaseLost),
        ("complete with the dead reconcile lease", &stale),
    )
}

async fn release_refused_after_the_outcome<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: c.broadcast("tx-a")?,
        amount: None,
    };
    c.expect(
        c.ledger.complete(&lease, &outcome).await.is_ok(),
        "complete failed",
    )?;
    let release = c.ledger.release(&lease).await;
    c.expect(
        release == Err(LedgerError::Conflict),
        ("release after the outcome", &release),
    )?;
    let replay = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        replay
            == Ok(Reservation::Settled {
                outcome,
                claimant: None,
            }),
        ("state after refused release", &replay),
    )
}

async fn expired_lease_is_lost<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let stale = c.acquire(&key("a"), 10).await?;
    c.clock.advance(Duration::from_secs(9));
    let held = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(10))
        .await;
    c.expect(held == Ok(Reservation::InFlight), ("before expiry", &held))?;
    c.clock.advance(Duration::from_secs(1));
    let fresh = c.acquire(&key("a"), 10).await?;
    c.expect(fresh != stale, "takeover reused the stale lease")?;
    let record = c
        .ledger
        .record_broadcast(&stale, &c.broadcast("tx-stale")?)
        .await;
    c.expect(
        record == Err(LedgerError::LeaseLost),
        ("stale record_broadcast", &record),
    )?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: c.broadcast("tx-stale")?,
        amount: None,
    };
    let complete = c.ledger.complete(&stale, &outcome).await;
    c.expect(
        complete == Err(LedgerError::LeaseLost),
        ("stale complete", &complete),
    )?;
    let release = c.ledger.release(&stale).await;
    c.expect(
        release == Err(LedgerError::LeaseLost),
        ("stale release", &release),
    )?;
    let state = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(10))
        .await;
    c.expect(
        state == Ok(Reservation::InFlight),
        ("fresh holder kept the key", &state),
    )
}

async fn claimant_is_stored_with_the_first_reservation<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let a = c.claimant("A")?;
    let b = c.claimant("B")?;
    let lease = c.acquire_claimed(&key("a"), Some(&a), 60).await?;
    let second = c
        .ledger
        .reserve(&key("a"), Some(&b), Duration::from_secs(60))
        .await;
    c.expect(
        second == Ok(Reservation::InFlight),
        ("second claimant reserve", &second),
    )?;
    let sent = c.broadcast("tx-a")?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    for caller in [Some(&b), None] {
        let pending = c
            .ledger
            .reserve(&key("a"), caller, Duration::from_secs(60))
            .await;
        c.expect(
            matches!(
                &pending,
                Ok(Reservation::Pending {
                    claimant: Some(found),
                    ..
                }) if *found == a
            ),
            ("pending claimant", caller, &pending),
        )?;
    }
    let outcome = SettledOutcome::Confirmed {
        broadcast: sent,
        amount: None,
    };
    c.expect(
        c.ledger.complete(&lease, &outcome).await == Ok(Completion::Stored),
        "complete failed",
    )?;
    let settled = c
        .ledger
        .reserve(&key("a"), Some(&b), Duration::from_secs(60))
        .await;
    c.expect(
        matches!(
            &settled,
            Ok(Reservation::Settled {
                claimant: Some(found),
                ..
            }) if *found == a
        ),
        ("settled claimant", &settled),
    )?;

    let keyless = c.acquire(&key("keyless"), 60).await?;
    c.expect(
        c.ledger
            .record_broadcast(&keyless, &c.broadcast("tx-keyless")?)
            .await
            .is_ok(),
        "keyless record_broadcast failed",
    )?;
    let pending = c
        .ledger
        .reserve(&key("keyless"), Some(&a), Duration::from_secs(60))
        .await;
    c.expect(
        matches!(&pending, Ok(Reservation::Pending { claimant: None, .. })),
        ("keyless pending claimant", &pending),
    )
}

async fn a_released_key_forgets_its_claimant<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let a = c.claimant("A")?;
    let b = c.claimant("B")?;
    let first = c.acquire_claimed(&key("a"), Some(&a), 60).await?;
    c.expect(c.ledger.release(&first).await.is_ok(), "release failed")?;
    let lease = c.acquire_claimed(&key("a"), Some(&b), 60).await?;
    c.expect(
        c.ledger
            .record_broadcast(&lease, &c.broadcast("tx-a")?)
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    let pending = c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await;
    c.expect(
        matches!(
            &pending,
            Ok(Reservation::Pending {
                claimant: Some(found),
                ..
            }) if *found == b
        ),
        ("claimant after release", &pending),
    )
}

async fn complete_reports_the_transition_once<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let sent = c.broadcast("tx-a")?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    let reconcile = match c
        .ledger
        .reserve(&key("a"), None, Duration::from_secs(60))
        .await
    {
        Ok(Reservation::Pending {
            lease: reconcile, ..
        }) => reconcile,
        unexpected => return c.fail(("expected Pending", unexpected)),
    };
    let outcome = SettledOutcome::Confirmed {
        broadcast: sent.clone(),
        amount: None,
    };
    c.expect(
        c.ledger.complete(&lease, &outcome).await == Ok(Completion::Stored),
        "first complete",
    )?;
    c.expect(
        c.ledger.complete(&lease, &outcome).await == Ok(Completion::AlreadyStored),
        "holder repeat",
    )?;
    c.expect(
        c.ledger.complete(&reconcile, &outcome).await == Ok(Completion::AlreadyStored),
        "reconcile repeat",
    )?;
    let different = SettledOutcome::Failed {
        finalized: false,
        broadcast: sent,
        rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
    };
    let conflict = c.ledger.complete(&reconcile, &different).await;
    c.expect(
        conflict == Err(LedgerError::Conflict),
        ("different outcome accepted", &conflict),
    )
}

async fn concurrent_completes_make_one_transition<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let sent = c.broadcast("tx-a")?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    let mut leases = vec![lease];
    for _ in 0..3 {
        match c
            .ledger
            .reserve(&key("a"), None, Duration::from_secs(60))
            .await
        {
            Ok(Reservation::Pending {
                lease: reconcile, ..
            }) => leases.push(reconcile),
            unexpected => return c.fail(("expected Pending", unexpected)),
        }
    }
    let outcome = SettledOutcome::Confirmed {
        broadcast: sent,
        amount: None,
    };
    let mut calls = Vec::new();
    for round in 0..8 {
        let Some(selected) = leases.get(round % leases.len()) else {
            return c.fail("missing lease");
        };
        calls.push(c.ledger.complete(selected, &outcome));
    }
    let results = complete_together(&mut calls).await;
    let stored = results
        .iter()
        .filter(|result| **result == Ok(Completion::Stored))
        .count();
    let already = results
        .iter()
        .filter(|result| **result == Ok(Completion::AlreadyStored))
        .count();
    c.expect(
        stored == 1 && already == 7,
        ("concurrent completions", &results),
    )
}

async fn complete_together(
    calls: &mut [r402_core::BoxFuture<'_, Result<Completion, LedgerError>>],
) -> Vec<Result<Completion, LedgerError>> {
    use std::future::poll_fn;
    use std::task::Poll;

    let mut results: Vec<Option<Result<Completion, LedgerError>>> = Vec::new();
    results.resize_with(calls.len(), || None);
    poll_fn(|cx| {
        for (index, call) in calls.iter_mut().enumerate() {
            if results.get(index).is_some_and(Option::is_some) {
                continue;
            }
            if let Poll::Ready(result) = call.as_mut().poll(cx)
                && let Some(slot) = results.get_mut(index)
            {
                *slot = Some(result);
            }
        }
        if results.iter().all(Option::is_some) {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
    results.into_iter().flatten().collect()
}

async fn capacity_fails_closed<L: SettlementLedger>(
    c: Case<L>,
    capacity: usize,
) -> Result<(), SuiteFailure> {
    for i in 0..capacity {
        c.acquire(&key(&i.to_string()), 10).await?;
    }
    let over = c
        .ledger
        .reserve(&key("over"), None, Duration::from_secs(10))
        .await;
    c.expect(
        over == Err(LedgerError::Full),
        ("reserve beyond capacity", &over),
    )?;
    let live = c
        .ledger
        .reserve(&key("0"), None, Duration::from_secs(10))
        .await;
    c.expect(
        live == Ok(Reservation::InFlight),
        ("live reservation evicted", &live),
    )?;
    c.clock.advance(Duration::from_secs(10));
    c.acquire(&key("over"), 10).await.map(drop)
}

async fn pinned_broadcast<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let payment = key("pinned");
    let holder = c.acquire(&payment, 1).await?;
    let mut original = c.broadcast("tx-pinned")?;
    original.context = Some(Box::new(r402_core::settlement::Reconciliation {
        binding: [5; 32],
        evidence: vec![9],
    }));
    c.expect(
        c.ledger.record_broadcast(&holder, &original).await.is_ok(),
        "record failed",
    )?;
    c.clock.advance(Duration::from_secs(1));
    let Ok(Reservation::Pending {
        lease, broadcast, ..
    }) = c
        .ledger
        .reserve(&payment, None, Duration::from_secs(1))
        .await
    else {
        return c.fail("pending was evicted");
    };
    c.expect(original == broadcast, "changed admission")?;
    let wrong = SettledOutcome::Confirmed {
        broadcast: c.broadcast("tx-pinned")?,
        amount: None,
    };
    c.expect(
        matches!(
            c.ledger.complete(&lease, &wrong).await,
            Err(LedgerError::Conflict)
        ),
        "changed context was accepted",
    )?;
    let final_failure = SettledOutcome::Failed {
        broadcast: original,
        finalized: true,
        rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
    };
    c.expect(
        matches!(
            c.ledger.complete(&lease, &final_failure).await,
            Ok(Completion::Stored)
        ),
        "finalized execution failure was not recorded",
    )?;
    let next = c.acquire(&payment, 3).await?;
    c.expect(
        matches!(c.ledger.release(&holder).await, Err(LedgerError::LeaseLost)),
        "stale release after reclaim",
    )?;
    c.expect(c.ledger.release(&next).await.is_ok(), "new lease lost")
}
