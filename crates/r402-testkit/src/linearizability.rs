//! Linearizability of a concurrent ledger history against the reference
//! model.
//!
//! The differential driver checks a single-process ledger in completion
//! order. A ledger shared by several processes needs more: each call is
//! recorded with the interval in which it ran, and the history is accepted
//! if some total order of the calls that respects real time (a call that
//! returned before another started comes first) is accepted call by call
//! by [`ModelLedger`]. A call whose process was killed before it returned
//! has no end and no answer: it may have taken effect at any point after
//! it started, or not at all.
//!
//! Linearizability is a local property, so the check runs per settlement
//! key: every key is an independent object of the model. The partition is
//! exact only while capacity plays no part, so the model has unbounded
//! capacity here and a [`LedgerError::Full`](r402_core::settlement::LedgerError::Full)
//! answer is never linearizable. The search is the Wing–Gong backtracking
//! search with a memo of visited (linearized set, model state) pairs, which
//! collapses the orders of commuting calls.

use std::collections::{BTreeMap, HashSet};

use r402_core::settlement::SettlementKey;

use crate::model::{ModelLedger, Violation};
use crate::trace::{Event, Record};

/// One ledger call of a concurrent history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// When the call started, from the monotonic source every caller of the
    /// history shares; any unit.
    pub start: u64,
    /// When it returned, from the same source; `None` when the caller died
    /// before the call returned.
    pub end: Option<u64>,
    /// The ledger event: the operation, its answer, and in `at` the ledger
    /// clock reading the call used. For a call without an end the answer is
    /// ignored and `at` must be a reading no later than the one the ledger
    /// could have used (histories with unanswered calls should use TTLs no
    /// expiry can reach during the run). `task` names the caller.
    pub record: Record,
}

impl Call {
    const fn key(&self) -> Option<&SettlementKey> {
        match &self.record.event {
            Event::Reserve {
                key,
                injected: false,
                ..
            } => Some(key),
            Event::RecordBroadcast {
                lease,
                injected: false,
                ..
            }
            | Event::Complete {
                lease,
                injected: false,
                ..
            }
            | Event::Release {
                lease,
                injected: false,
                ..
            } => Some(lease.key()),
            _ => None,
        }
    }
}

/// Checks that `calls` is linearizable with respect to [`ModelLedger`].
///
/// # Errors
///
/// A [`Violation`] naming a call that no linearization of its key's
/// history can place, or a call that is not an uninjected ledger call.
pub fn check(calls: &[Call]) -> Result<(), Violation> {
    let mut per_key: BTreeMap<&SettlementKey, Vec<&Call>> = BTreeMap::new();
    for call in calls {
        let Some(key) = call.key() else {
            return Err(Violation {
                rule: "linearizability: not an uninjected ledger call",
                record: Some(Box::new(call.record.clone())),
            });
        };
        per_key.entry(key).or_default().push(call);
    }
    per_key.into_values().try_for_each(|mut history| {
        history.sort_by_key(|call| call.start);
        check_key(&history)
    })
}

struct Frame {
    model: ModelLedger,
    done: Vec<bool>,
    candidates: Vec<usize>,
    next: usize,
}

fn candidates(history: &[&Call], done: &[bool]) -> Vec<usize> {
    let pending = || {
        history
            .iter()
            .zip(done)
            .enumerate()
            .filter(|(_, (_, done))| !**done)
            .map(|(index, (call, _))| (index, *call))
    };
    let horizon = pending()
        .filter_map(|(_, call)| call.end)
        .min()
        .unwrap_or(u64::MAX);
    pending()
        .filter(|(_, call)| call.start <= horizon)
        .map(|(index, _)| index)
        .collect()
}

fn finished(history: &[&Call], done: &[bool]) -> bool {
    history
        .iter()
        .zip(done)
        .all(|(call, done)| *done || call.end.is_none())
}

fn count(done: &[bool]) -> usize {
    done.iter().filter(|done| **done).count()
}

fn check_key(history: &[&Call]) -> Result<(), Violation> {
    let initial = vec![false; history.len()];
    if finished(history, &initial) {
        return Ok(());
    }
    let mut failed: HashSet<(Vec<bool>, String)> = HashSet::new();
    let mut deepest = initial.clone();
    let mut stack = vec![Frame {
        model: ModelLedger::new(usize::MAX),
        candidates: candidates(history, &initial),
        done: initial,
        next: 0,
    }];
    while let Some(frame) = stack.last_mut() {
        let Some(&index) = frame.candidates.get(frame.next) else {
            if let Some(exhausted) = stack.pop() {
                failed.insert((exhausted.done, format!("{:?}", exhausted.model)));
            }
            continue;
        };
        frame.next += 1;
        let Some(call) = history.get(index) else {
            continue;
        };
        let mut model = frame.model.clone();
        if call.end.is_some() {
            if model.apply(&call.record).is_err() {
                continue;
            }
        } else {
            model.apply_unanswered(&call.record);
        }
        let mut done = frame.done.clone();
        if let Some(slot) = done.get_mut(index) {
            *slot = true;
        }
        if finished(history, &done) {
            return Ok(());
        }
        if count(&done) > count(&deepest) {
            deepest.clone_from(&done);
        }
        if failed.contains(&(done.clone(), format!("{model:?}"))) {
            continue;
        }
        stack.push(Frame {
            model,
            candidates: candidates(history, &done),
            done,
            next: 0,
        });
    }
    let stuck = history
        .iter()
        .zip(&deepest)
        .find(|(call, placed)| !**placed && call.end.is_some())
        .map(|(call, _)| Box::new(call.record.clone()));
    Err(Violation {
        rule: "linearizability: no order of the calls on this key is accepted by the model",
        record: stuck,
    })
}
