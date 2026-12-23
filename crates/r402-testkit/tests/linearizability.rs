//! The linearizability check on hand-written concurrent histories.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration tests")]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::time::Duration;

use r402_core::settlement::{
    Broadcast, Completion, Lease, LedgerError, Reservation, SettledOutcome, SettlementKey, TxRef,
};
use r402_core::time::UnixTime;
use r402_testkit::linearizability::{Call, check};
use r402_testkit::trace::{Event, Record};

const AT: UnixTime = UnixTime::from_secs(1_000);

fn key() -> SettlementKey {
    SettlementKey::new("k")
}

const fn call(task: usize, start: u64, end: Option<u64>, event: Event) -> Call {
    Call {
        start,
        end,
        record: Record {
            task,
            at: AT,
            event,
        },
    }
}

fn reserve(result: Result<Reservation, LedgerError>) -> Event {
    Event::Reserve {
        key: key(),
        claimant: None,
        ttl: Duration::from_secs(60),
        injected: false,
        result,
    }
}

fn acquired(token: u64) -> Event {
    reserve(Ok(Reservation::Acquired(Lease::new(key(), token))))
}

fn broadcast() -> Broadcast {
    Broadcast {
        context: None,
        tx: TxRef::new("tx").unwrap(),
        payer: None,
    }
}

fn record(token: u64, result: Result<(), LedgerError>) -> Event {
    Event::RecordBroadcast {
        lease: Lease::new(key(), token),
        broadcast: broadcast(),
        injected: false,
        result,
    }
}

#[test]
fn overlapping_calls_may_take_effect_in_either_order() {
    let history = [
        call(0, 0, Some(10), reserve(Ok(Reservation::InFlight))),
        call(1, 1, Some(9), acquired(0)),
    ];
    assert!(check(&history).is_ok());
}

#[test]
fn a_call_that_returned_before_another_started_comes_first() {
    let history = [
        call(0, 0, Some(5), reserve(Ok(Reservation::InFlight))),
        call(1, 6, Some(9), acquired(0)),
    ];
    let violation = check(&history).unwrap_err();
    assert!(
        violation.rule.starts_with("linearizability"),
        "{violation:?}"
    );
}

#[test]
fn two_holders_of_one_key_are_never_linearizable() {
    let history = [
        call(0, 0, Some(10), acquired(0)),
        call(1, 0, Some(10), acquired(2)),
    ];
    assert!(check(&history).is_err());
}

#[test]
fn an_unanswered_call_may_have_taken_effect_or_not() {
    let took_effect = [
        call(0, 0, None, acquired(0)),
        call(1, 5, Some(6), reserve(Ok(Reservation::InFlight))),
    ];
    assert!(check(&took_effect).is_ok());
    let did_not = [
        call(0, 0, None, acquired(0)),
        call(1, 5, Some(6), acquired(2)),
    ];
    assert!(check(&did_not).is_ok());
}

#[test]
fn an_unanswered_record_is_seen_by_later_reconcilers_or_not() {
    let pending = Reservation::Pending {
        lease: Lease::new(key(), 1),
        broadcast: broadcast(),
        claimant: None,
    };
    let seen = [
        call(0, 0, Some(1), acquired(0)),
        call(0, 2, None, record(0, Ok(()))),
        call(1, 5, Some(6), reserve(Ok(pending))),
    ];
    assert!(check(&seen).is_ok());
    let not_seen = [
        call(0, 0, Some(1), acquired(0)),
        call(0, 2, None, record(0, Ok(()))),
        call(1, 5, Some(6), reserve(Ok(Reservation::InFlight))),
    ];
    assert!(check(&not_seen).is_ok());
    let before_it_started = [
        call(0, 0, Some(1), acquired(0)),
        call(
            1,
            1,
            Some(2),
            reserve(Ok(Reservation::Pending {
                lease: Lease::new(key(), 1),
                broadcast: broadcast(),
                claimant: None,
            })),
        ),
        call(0, 3, None, record(0, Ok(()))),
    ];
    assert!(check(&before_it_started).is_err());
}

#[test]
fn concurrent_completions_store_once() {
    let outcome = SettledOutcome::Confirmed {
        broadcast: broadcast(),
        amount: None,
    };
    let complete = |token, result| Event::Complete {
        lease: Lease::new(key(), token),
        outcome: outcome.clone(),
        injected: false,
        result,
    };
    let pending = Reservation::Pending {
        lease: Lease::new(key(), 1),
        broadcast: broadcast(),
        claimant: None,
    };
    let prefix = [
        call(0, 0, Some(1), acquired(0)),
        call(0, 2, Some(3), record(0, Ok(()))),
        call(1, 4, Some(5), reserve(Ok(pending))),
    ];
    let once = [
        call(0, 6, Some(9), complete(0, Ok(Completion::AlreadyStored))),
        call(1, 6, Some(9), complete(1, Ok(Completion::Stored))),
    ];
    let twice = [
        call(0, 6, Some(9), complete(0, Ok(Completion::Stored))),
        call(1, 6, Some(9), complete(1, Ok(Completion::Stored))),
    ];
    assert!(check(&[prefix.as_slice(), &once].concat()).is_ok());
    assert!(check(&[prefix.as_slice(), &twice].concat()).is_err());
}

#[test]
fn a_full_answer_is_never_linearizable() {
    let history = [call(0, 0, Some(1), reserve(Err(LedgerError::Full)))];
    assert!(check(&history).is_err());
}

#[test]
fn keys_are_checked_independently() {
    let other = Event::Reserve {
        key: SettlementKey::new("other"),
        claimant: None,
        ttl: Duration::from_secs(60),
        injected: false,
        result: Ok(Reservation::Acquired(Lease::new(
            SettlementKey::new("other"),
            0,
        ))),
    };
    let history = [call(0, 0, Some(1), acquired(0)), call(1, 2, Some(3), other)];
    assert!(check(&history).is_ok());
}
