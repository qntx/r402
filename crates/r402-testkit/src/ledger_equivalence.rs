//! Observational equivalence between a ledger under test and `MemoryLedger`.

use std::sync::Arc;
use std::time::Duration;

use futures_executor::block_on;
use proptest::prelude::*;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::ledger::MemoryLedger;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Lease, Reservation, SettledOutcome, SettlementKey, SettlementLedger,
    TxRef,
};
use r402_core::time::{Clock, UnixTime};

use crate::time::ManualClock;

const CAPACITY: usize = 3;

/// A lease reference in a generated operation: either a lease issued by
/// an earlier reservation or a forged key/token pair.
#[derive(Clone, Copy, Debug)]
pub enum LeaseRef {
    /// The lease issued at this index modulo the number issued so far.
    Issued(usize),
    /// A lease never issued by the ledger.
    Forged(u8, u64),
}

/// One generated ledger or clock operation.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Reserve a key with a claimant choice and TTL in seconds.
    Reserve {
        /// The key choice.
        key: u8,
        /// The claimant choice.
        claimant: u8,
        /// The TTL in seconds.
        ttl: u64,
    },
    /// Record a transaction for a lease.
    Record {
        /// The lease reference.
        lease: LeaseRef,
        /// The transaction choice.
        tx: u8,
        /// Whether a payer is present.
        payer: bool,
    },
    /// Complete a lease with an outcome choice.
    Complete {
        /// The lease reference.
        lease: LeaseRef,
        /// The outcome choice.
        outcome: u8,
    },
    /// Release a lease.
    Release {
        /// The lease reference.
        lease: LeaseRef,
    },
    /// Advance the manual clock by seconds.
    Advance {
        /// The number of seconds.
        secs: u64,
    },
    /// Sweep a bounded number of rows when the ledger supports sweeping.
    Sweep {
        /// The row bound.
        max: usize,
    },
}

fn lease_ref() -> impl Strategy<Value = LeaseRef> {
    prop_oneof![
        6 => any::<usize>().prop_map(LeaseRef::Issued),
        1 => (0_u8..4, 0_u64..24).prop_map(|(key, token)| LeaseRef::Forged(key, token)),
    ]
}

/// The operation strategy of the equivalence property.
pub fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (0_u8..5, 0_u8..3, 1_u64..20).prop_map(|(key, claimant, ttl)| Op::Reserve { key, claimant, ttl }),
        3 => (lease_ref(), 0_u8..3, any::<bool>()).prop_map(|(lease, tx, payer)| Op::Record { lease, tx, payer }),
        3 => (lease_ref(), 0_u8..6).prop_map(|(lease, outcome)| Op::Complete { lease, outcome }),
        2 => lease_ref().prop_map(|lease| Op::Release { lease }),
        2 => (1_u64..8).prop_map(|secs| Op::Advance { secs }),
        1 => (0_usize..4).prop_map(|max| Op::Sweep { max }),
    ]
}

fn key(n: u8) -> SettlementKey {
    SettlementKey::new(format!("eip155:8453/key/{n}"))
}

fn valid<T, E>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|_| unreachable!("fixed test value is valid"))
}

fn claimant(n: u8) -> Option<ClaimantKey> {
    match n {
        0 => None,
        1 => Some(valid(ClaimantKey::new("A"))),
        _ => Some(valid(ClaimantKey::new("request-b"))),
    }
}

fn broadcast(tx: u8, payer: bool) -> Broadcast {
    Broadcast {
        context: None,
        tx: valid(TxRef::new(format!("0xtx{tx}"))),
        payer: payer.then(|| "0xpayer".to_owned()),
    }
}

fn outcome(n: u8) -> SettledOutcome {
    let broadcast = broadcast(n % 2, n.is_multiple_of(3));
    match n {
        0 => SettledOutcome::Confirmed {
            broadcast,
            amount: None,
        },
        1 => SettledOutcome::Confirmed {
            broadcast,
            amount: Some(valid("1000".parse())),
        },
        2 => SettledOutcome::Confirmed {
            broadcast,
            amount: Some(valid("01000".parse())),
        },
        3 => SettledOutcome::Failed {
            finalized: false,
            broadcast,
            rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
        },
        4 => SettledOutcome::Failed {
            finalized: false,
            broadcast,
            rejection: Rejection::new(&ErrorCode::InvalidTransactionState)
                .with_message("reverted: \"quoted\" \u{e9}")
                .with_payer("0xother"),
        },
        _ => SettledOutcome::Failed {
            finalized: false,
            broadcast,
            rejection: Rejection::new(&ErrorCode::InsufficientFunds).with_payer("0xpayer"),
        },
    }
}

fn resolve(leases: &[Lease], lease: &LeaseRef) -> Option<Lease> {
    match lease {
        LeaseRef::Issued(i) if !leases.is_empty() => leases.get(i % leases.len()).cloned(),
        LeaseRef::Issued(_) => None,
        LeaseRef::Forged(k, token) => Some(Lease::new(key(*k), *token)),
    }
}

/// Runs one operation sequence against a ledger made by `make` and against
/// `MemoryLedger` on the same manual clock.
///
/// Every answer must be identical, lease tokens included. `sweep`, when
/// present, drives the tested ledger's bounded expiry sweep; sweeping must
/// never change an answer.
///
/// # Panics
///
/// When the tested ledger and `MemoryLedger` answer differently.
pub fn check<L, S>(make: impl FnOnce(Arc<dyn Clock>) -> L, sweep: Option<&S>, ops: &[Op])
where
    L: SettlementLedger,
    S: Fn(&L, usize),
{
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)));
    let shared: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let memory = MemoryLedger::new(CAPACITY, Arc::clone(&shared));
    let ledger = make(shared);
    let mut issued: Vec<Lease> = Vec::new();
    for (step, op) in ops.iter().enumerate() {
        match op {
            Op::Reserve {
                key: k,
                claimant: c,
                ttl,
            } => {
                let (k, c, ttl) = (key(*k), claimant(*c), Duration::from_secs(*ttl));
                let expected = block_on(memory.reserve(&k, c.as_ref(), ttl));
                let actual = block_on(ledger.reserve(&k, c.as_ref(), ttl));
                assert_eq!(actual, expected, "step {step}: {op:?}");
                if let Ok(Reservation::Acquired(lease) | Reservation::Pending { lease, .. }) =
                    expected
                {
                    issued.push(lease);
                }
            }
            Op::Record { lease, tx, payer } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let b = broadcast(*tx, *payer);
                let expected = block_on(memory.record_broadcast(&lease, &b));
                let actual = block_on(ledger.record_broadcast(&lease, &b));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Complete { lease, outcome: o } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let o = outcome(*o);
                let expected = block_on(memory.complete(&lease, &o));
                let actual = block_on(ledger.complete(&lease, &o));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Release { lease } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let expected = block_on(memory.release(&lease));
                let actual = block_on(ledger.release(&lease));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Advance { secs } => clock.advance(Duration::from_secs(*secs)),
            Op::Sweep { max } => {
                if let Some(sweep) = sweep {
                    sweep(&ledger, *max);
                }
            }
        }
    }
    for k in 0..5 {
        let expected = block_on(memory.reserve(&key(k), None, Duration::from_secs(1)));
        let actual = block_on(ledger.reserve(&key(k), None, Duration::from_secs(1)));
        assert_eq!(actual, expected, "final state of key {k}");
    }
}
