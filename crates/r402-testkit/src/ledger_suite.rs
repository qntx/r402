//! The ledger conformance suite every [`SettlementLedger`] backend runs.
//!
//! Each case builds a fresh ledger with `make`, handing it a manual clock
//! the suite advances, and checks one rule of the ledger contract: atomic
//! reservation, the reconcile and replay answers, lease takeover after
//! expiry, release only before a broadcast, and fail-closed capacity.

use std::sync::Arc;
use std::time::Duration;

use r402_core::error::{ErrorCode, Rejection};
use r402_core::settlement::{
    Broadcast, Lease, LedgerError, Reservation, SettledOutcome, SettlementKey, SettlementLedger,
    TxRef,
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
        match self.ledger.reserve(key, Duration::from_secs(ttl)).await {
            Ok(Reservation::Acquired(lease)) => Ok(lease),
            other => self.fail(("expected Acquired", other)),
        }
    }
}

fn key(name: &str) -> SettlementKey {
    SettlementKey::new(format!("suite:{name}"))
}

fn broadcast(tx: &str) -> Broadcast {
    Broadcast {
        tx: TxRef::new(tx),
        payer: Some("payer".to_owned()),
    }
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
    release_refused_after_broadcast(case("release refused after broadcast")).await?;
    expired_lease_is_lost(case("expired lease is lost")).await?;
    capacity_fails_closed(case("capacity fails closed"), capacity).await
}

async fn reserve_is_exclusive<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let second = c.ledger.reserve(&key("a"), Duration::from_secs(60)).await;
    c.expect(
        second == Ok(Reservation::InFlight),
        ("second reserve", &second),
    )?;
    let other = c.acquire(&key("b"), 60).await?;
    c.expect(lease.key() != other.key(), "distinct keys share a lease")
}

async fn pending_is_reconciled<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let sent = broadcast("tx-a");
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "record_broadcast failed",
    )?;
    c.expect(
        c.ledger.record_broadcast(&lease, &sent).await.is_ok(),
        "repeated record_broadcast failed",
    )?;
    let other = c.ledger.record_broadcast(&lease, &broadcast("tx-b")).await;
    c.expect(
        other == Err(LedgerError::Conflict),
        ("second broadcast recorded", &other),
    )?;
    match c.ledger.reserve(&key("a"), Duration::from_secs(60)).await {
        Ok(Reservation::Pending {
            lease: shared,
            broadcast: found,
        }) => c.expect(
            shared == lease && found == sent,
            ("pending answer", &shared, &found),
        ),
        unexpected => c.fail(("expected Pending", unexpected)),
    }
}

async fn settled_is_replayed<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    let outcome = SettledOutcome::Confirmed {
        broadcast: broadcast("tx-a"),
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
        broadcast: broadcast("tx-a"),
        rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
    };
    let different = c.ledger.complete(&lease, &failed).await;
    c.expect(
        different == Err(LedgerError::Conflict),
        ("different outcome accepted", &different),
    )?;
    let replay = c.ledger.reserve(&key("a"), Duration::from_secs(60)).await;
    c.expect(
        replay == Ok(Reservation::Settled(outcome)),
        ("replay", &replay),
    )
}

async fn release_frees_before_broadcast<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    c.expect(c.ledger.release(&lease).await.is_ok(), "release failed")?;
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

async fn release_refused_after_broadcast<L: SettlementLedger>(
    c: Case<L>,
) -> Result<(), SuiteFailure> {
    let lease = c.acquire(&key("a"), 60).await?;
    c.expect(
        c.ledger
            .record_broadcast(&lease, &broadcast("tx-a"))
            .await
            .is_ok(),
        "record_broadcast failed",
    )?;
    let release = c.ledger.release(&lease).await;
    c.expect(
        release == Err(LedgerError::Conflict),
        ("release after broadcast", &release),
    )?;
    let state = c.ledger.reserve(&key("a"), Duration::from_secs(60)).await;
    c.expect(
        matches!(state, Ok(Reservation::Pending { .. })),
        ("state after refused release", &state),
    )
}

async fn expired_lease_is_lost<L: SettlementLedger>(c: Case<L>) -> Result<(), SuiteFailure> {
    let stale = c.acquire(&key("a"), 10).await?;
    c.clock.advance(Duration::from_secs(9));
    let held = c.ledger.reserve(&key("a"), Duration::from_secs(10)).await;
    c.expect(held == Ok(Reservation::InFlight), ("before expiry", &held))?;
    c.clock.advance(Duration::from_secs(1));
    let fresh = c.acquire(&key("a"), 10).await?;
    c.expect(fresh != stale, "takeover reused the stale lease")?;
    let record = c
        .ledger
        .record_broadcast(&stale, &broadcast("tx-stale"))
        .await;
    c.expect(
        record == Err(LedgerError::LeaseLost),
        ("stale record_broadcast", &record),
    )?;
    let release = c.ledger.release(&stale).await;
    c.expect(
        release == Err(LedgerError::LeaseLost),
        ("stale release", &release),
    )?;
    let state = c.ledger.reserve(&key("a"), Duration::from_secs(10)).await;
    c.expect(
        state == Ok(Reservation::InFlight),
        ("fresh holder kept the key", &state),
    )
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
        .reserve(&key("over"), Duration::from_secs(10))
        .await;
    c.expect(
        over == Err(LedgerError::Full),
        ("reserve beyond capacity", &over),
    )?;
    let live = c.ledger.reserve(&key("0"), Duration::from_secs(10)).await;
    c.expect(
        live == Ok(Reservation::InFlight),
        ("live reservation evicted", &live),
    )?;
    c.clock.advance(Duration::from_secs(10));
    c.acquire(&key("over"), 10).await.map(drop)
}
