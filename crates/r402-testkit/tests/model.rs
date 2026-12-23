//! Unit tests of the reference model's claimant rules.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "test file")]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::collections::BTreeMap;
use std::time::Duration;

use r402_core::network::Network;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, Reservation, SettledOutcome,
    SettlementKey, TxRef,
};
use r402_core::time::UnixTime;
use r402_testkit::differential::check_success_reach;
use r402_testkit::model::{ModelLedger, check_task, outcome_response};
use r402_testkit::trace::{Event, Record};

fn network() -> Network {
    "fake:test".parse().unwrap()
}

fn claimant(value: &str) -> ClaimantKey {
    ClaimantKey::new(value).unwrap()
}

fn broadcast() -> Broadcast {
    Broadcast {
        context: None,
        tx: TxRef::new("tx-1").unwrap(),
        payer: Some("payer".to_owned()),
    }
}

fn outcome() -> SettledOutcome {
    SettledOutcome::Confirmed {
        broadcast: broadcast(),
        amount: None,
    }
}

const fn record(task: usize, at: u64, event: Event) -> Record {
    Record {
        task,
        at: UnixTime::from_secs(at),
        event,
    }
}

#[test]
fn a_foreign_caller_returning_success_is_a_task_violation() {
    let key = SettlementKey::new("payment");
    let outcome = outcome();
    let caller = claimant("B");
    let stored = claimant("A");
    let records = vec![
        record(
            1,
            10,
            Event::Reserve {
                key,
                claimant: Some(caller),
                ttl: Duration::from_secs(60),
                injected: false,
                result: Ok(Reservation::Settled {
                    outcome: outcome.clone(),
                    claimant: Some(stored),
                }),
            },
        ),
        record(
            1,
            10,
            Event::Done(Ok(outcome_response(&network(), &outcome))),
        ),
    ];
    let violation = check_task(&records, &network(), UnixTime::from_secs(20)).unwrap_err();
    assert_eq!(violation.rule, "response differs from the model");
}

#[test]
fn two_open_successes_of_one_payment_are_a_global_violation() {
    let mut successes = BTreeMap::new();
    successes.insert(0, vec![(None, true), (None, true)]);
    let violation = check_success_reach(&successes).unwrap_err();
    assert_eq!(
        violation.rule,
        "a payment's nonzero success reached more than one claimant"
    );
}

#[test]
fn no_charge_successes_never_count_as_charges() {
    let mut successes = BTreeMap::new();
    successes.insert(
        0_usize,
        vec![
            (None, false),
            (Some(claimant("A")), false),
            (Some(claimant("B")), false),
        ],
    );
    assert!(check_success_reach(&successes).is_ok());
    successes.insert(
        1_usize,
        vec![(None, false), (Some(claimant("A")), false), (None, true)],
    );
    assert!(check_success_reach(&successes).is_ok());
}

#[test]
fn a_different_stored_claimant_is_a_ledger_violation() {
    let key = SettlementKey::new("payment");
    let holder = Lease::new(key.clone(), 0);
    let reconcile = Lease::new(key.clone(), 1);
    let sent = broadcast();
    let mut model = ModelLedger::new(8);
    for event in [
        Event::Reserve {
            key: key.clone(),
            claimant: Some(claimant("A")),
            ttl: Duration::from_secs(60),
            injected: false,
            result: Ok(Reservation::Acquired(holder.clone())),
        },
        Event::RecordBroadcast {
            lease: holder,
            broadcast: sent.clone(),
            injected: false,
            result: Ok(()),
        },
    ] {
        model.apply(&record(0, 1, event)).unwrap();
    }
    let wrong = record(
        1,
        2,
        Event::Reserve {
            key,
            claimant: Some(claimant("B")),
            ttl: Duration::from_secs(60),
            injected: false,
            result: Ok(Reservation::Pending {
                lease: reconcile,
                broadcast: sent,
                claimant: Some(claimant("B")),
            }),
        },
    );
    let violation = model.apply(&wrong).unwrap_err();
    assert_eq!(
        violation.rule,
        "ledger: reserve answered differently from the model"
    );
}

#[test]
fn complete_answering_stored_twice_is_a_ledger_violation() {
    let key = SettlementKey::new("payment");
    let lease = Lease::new(key.clone(), 0);
    let outcome = outcome();
    let mut model = ModelLedger::new(8);
    model
        .apply(&record(
            0,
            1,
            Event::Reserve {
                key,
                claimant: None,
                ttl: Duration::from_secs(60),
                injected: false,
                result: Ok(Reservation::Acquired(lease.clone())),
            },
        ))
        .unwrap();
    let complete = |result: Result<Completion, LedgerError>| Event::Complete {
        lease: lease.clone(),
        outcome: outcome.clone(),
        injected: false,
        result,
    };
    model
        .apply(&record(0, 2, complete(Ok(Completion::Stored))))
        .unwrap();
    let violation = model
        .apply(&record(0, 3, complete(Ok(Completion::Stored))))
        .unwrap_err();
    assert_eq!(violation.rule, "ledger: answer differs from the model");
}
