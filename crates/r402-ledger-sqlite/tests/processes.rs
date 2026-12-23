//! Several processes share one ledger file: their concurrent histories are
//! linearizable with respect to the reference model, also when processes
//! are killed (`SIGKILL`) at random points, including in the middle of a
//! transaction, and restarted.
//!
//! Each worker is this test binary re-executed with `R402_SQL_WORKER`
//! set. It performs random ledger calls against the shared file, one at a
//! time, and announces each call on stdout before making it; the parent
//! timestamps the announcement and acknowledges it on stdin, and the
//! worker calls the ledger only after the acknowledgement and reports the
//! answer (with the ledger clock reading the call used) when it returns.
//! Every interval therefore comes from one monotonic source (the parent's
//! `Instant`) and contains the real call. A killed worker's last call may
//! have no answer: the check lets it take effect at any point after its
//! start, or not at all. After the workers, the parent reopens the file
//! and reserves every key, so the final state of every key is part of the
//! checked history, and runs SQLite's integrity check.
//!
//! The CI size is small; `R402_SQL_MP_OPS` (calls per worker per round),
//! `R402_SQL_MP_ROUNDS` and `R402_SQL_MP_SEED` set the long run.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration tests")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "test process plumbing and assertions"
)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use futures_executor::block_on;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, Reservation, SettledOutcome,
    SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::linearizability::{Call, check};
use r402_testkit::trace::{Event, Record};
use serde::{Deserialize, Serialize};

const WORKER_ENV: &str = "R402_SQL_WORKER";

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

struct SplitMix(u64);

impl SplitMix {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        let index = usize::try_from(self.below(u64::try_from(items.len()).unwrap())).unwrap();
        items.get(index).cloned()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Spec {
    path: String,
    seed: u64,
    ops: u64,
    keys: u64,
    ttl_ms: (u64, u64),
    stall_us: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WireOutcome {
    Confirmed {
        tx: String,
        payer: Option<String>,
        amount: Option<String>,
    },
    Failed {
        tx: String,
        payer: Option<String>,
        code: String,
        message: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WireOp {
    Reserve {
        key: String,
        claimant: Option<String>,
        ttl_nanos: u64,
    },
    Record {
        key: String,
        token: u64,
        tx: String,
        payer: Option<String>,
    },
    Complete {
        key: String,
        token: u64,
        outcome: WireOutcome,
    },
    Release {
        key: String,
        token: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WireError {
    Unavailable(String),
    Full,
    LeaseLost,
    Conflict,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WireReservation {
    Acquired {
        token: u64,
    },
    InFlight,
    Pending {
        token: u64,
        tx: String,
        payer: Option<String>,
        claimant: Option<String>,
    },
    Settled {
        outcome: WireOutcome,
        claimant: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum WireAnswer {
    Reserve(Result<WireReservation, WireError>),
    Unit(Result<(), WireError>),
    Complete(Result<bool, WireError>),
}

#[derive(Debug, Serialize, Deserialize)]
enum Message {
    Begin { op: WireOp, wall_nanos: u64 },
    Done { answer: WireAnswer, at_nanos: u64 },
}

fn nanos(at: UnixTime) -> u64 {
    u64::try_from(at.since_epoch().as_nanos()).unwrap()
}

const fn from_nanos(nanos: u64) -> UnixTime {
    UnixTime::from_duration(Duration::from_nanos(nanos))
}

fn wall() -> UnixTime {
    UnixTime::from_duration(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap(),
    )
}

/// The system clock, remembering its last reading: the reading the ledger
/// used for the call in flight (calls are made one at a time). With a
/// stall it then waits up to `stall_us` microseconds: the ledger reads the
/// clock inside its transaction, so the stall holds the transaction (and
/// the file's write lock) open, and a kill lands inside it more often.
struct RecordingClock {
    last: Mutex<Option<UnixTime>>,
    stall: Mutex<SplitMix>,
    stall_us: u64,
}

impl RecordingClock {
    const fn new(stall_us: u64, seed: u64) -> Self {
        Self {
            last: Mutex::new(None),
            stall: Mutex::new(SplitMix(seed)),
            stall_us,
        }
    }

    fn last(&self) -> UnixTime {
        self.last.lock().unwrap().unwrap()
    }
}

impl Clock for RecordingClock {
    fn now(&self) -> UnixTime {
        let now = wall();
        *self.last.lock().unwrap() = Some(now);
        if self.stall_us > 0 {
            let stall = self.stall.lock().unwrap().below(self.stall_us);
            #[allow(
                clippy::disallowed_methods,
                reason = "the stall runs on the ledger's own writer thread, never in async code"
            )]
            std::thread::sleep(Duration::from_micros(stall));
        }
        now
    }
}

fn claimant(key: &str) -> ClaimantKey {
    ClaimantKey::new(key).unwrap()
}

fn broadcast(tx: &str, payer: Option<&String>) -> Broadcast {
    Broadcast {
        context: None,
        tx: TxRef::new(tx).unwrap(),
        payer: payer.cloned(),
    }
}

fn to_outcome(wire: &WireOutcome) -> SettledOutcome {
    match wire {
        WireOutcome::Confirmed { tx, payer, amount } => SettledOutcome::Confirmed {
            broadcast: broadcast(tx, payer.as_ref()),
            amount: amount.as_ref().map(|a| a.parse().unwrap()),
        },
        WireOutcome::Failed {
            tx,
            payer,
            code,
            message,
        } => {
            let mut rejection = Rejection::from_code(code).unwrap();
            if let Some(message) = message {
                rejection = rejection.with_message(message.clone());
            }
            SettledOutcome::Failed {
                finalized: false,
                broadcast: broadcast(tx, payer.as_ref()),
                rejection,
            }
        }
    }
}

fn from_outcome(outcome: &SettledOutcome) -> WireOutcome {
    match outcome {
        SettledOutcome::Confirmed { broadcast, amount } => WireOutcome::Confirmed {
            tx: broadcast.tx.as_str().to_owned(),
            payer: broadcast.payer.clone(),
            amount: amount.as_ref().map(|a| a.as_str().to_owned()),
        },
        SettledOutcome::Failed {
            broadcast,
            rejection,
            ..
        } => WireOutcome::Failed {
            tx: broadcast.tx.as_str().to_owned(),
            payer: broadcast.payer.clone(),
            code: rejection.code().to_owned(),
            message: rejection.message().map(str::to_owned),
        },
    }
}

fn from_error(error: LedgerError) -> WireError {
    match error {
        LedgerError::Unavailable(text) => WireError::Unavailable(text),
        LedgerError::Full => WireError::Full,
        LedgerError::LeaseLost => WireError::LeaseLost,
        LedgerError::Conflict => WireError::Conflict,
    }
}

fn to_error(error: &WireError) -> LedgerError {
    match error {
        WireError::Unavailable(text) => LedgerError::Unavailable(text.clone()),
        WireError::Full => LedgerError::Full,
        WireError::LeaseLost => LedgerError::LeaseLost,
        WireError::Conflict => LedgerError::Conflict,
    }
}

fn to_reservation(key: &str, wire: &WireReservation) -> Reservation {
    let key = SettlementKey::new(key);
    match wire {
        WireReservation::Acquired { token } => Reservation::Acquired(Lease::new(key, *token)),
        WireReservation::InFlight => Reservation::InFlight,
        WireReservation::Pending {
            token,
            tx,
            payer,
            claimant: stored,
        } => Reservation::Pending {
            lease: Lease::new(key, *token),
            broadcast: broadcast(tx, payer.as_ref()),
            claimant: stored.as_deref().map(claimant),
        },
        WireReservation::Settled {
            outcome,
            claimant: stored,
        } => Reservation::Settled {
            outcome: to_outcome(outcome),
            claimant: stored.as_deref().map(claimant),
        },
    }
}

/// Turns one announced call and its answer (if any) into a testkit event.
fn event(op: &WireOp, answer: Option<&WireAnswer>) -> Event {
    let unit = |reply: Option<&WireAnswer>| match reply {
        Some(WireAnswer::Unit(result)) => result.clone().map_err(|e| to_error(&e)),
        _ => Ok(()),
    };
    match op {
        WireOp::Reserve {
            key,
            claimant: caller,
            ttl_nanos,
        } => Event::Reserve {
            key: SettlementKey::new(key.clone()),
            claimant: caller.as_deref().map(claimant),
            ttl: Duration::from_nanos(*ttl_nanos),
            injected: false,
            result: match answer {
                Some(WireAnswer::Reserve(result)) => result
                    .as_ref()
                    .map(|r| to_reservation(key, r))
                    .map_err(to_error),
                _ => Ok(Reservation::InFlight),
            },
        },
        WireOp::Record {
            key,
            token,
            tx,
            payer,
        } => Event::RecordBroadcast {
            lease: Lease::new(SettlementKey::new(key.clone()), *token),
            broadcast: broadcast(tx, payer.as_ref()),
            injected: false,
            result: unit(answer),
        },
        WireOp::Complete {
            key,
            token,
            outcome,
        } => Event::Complete {
            lease: Lease::new(SettlementKey::new(key.clone()), *token),
            outcome: to_outcome(outcome),
            injected: false,
            result: match answer {
                Some(WireAnswer::Complete(result)) => result
                    .as_ref()
                    .map(|stored| {
                        if *stored {
                            Completion::Stored
                        } else {
                            Completion::AlreadyStored
                        }
                    })
                    .map_err(to_error),
                _ => Ok(Completion::Stored),
            },
        },
        WireOp::Release { key, token } => Event::Release {
            lease: Lease::new(SettlementKey::new(key.clone()), *token),
            injected: false,
            result: unit(answer),
        },
    }
}

fn perform(ledger: &SqliteLedger, op: &WireOp) -> WireAnswer {
    match op {
        WireOp::Reserve {
            key,
            claimant: caller,
            ttl_nanos,
        } => {
            let key = SettlementKey::new(key.clone());
            let caller = caller.as_deref().map(claimant);
            let result =
                block_on(ledger.reserve(&key, caller.as_ref(), Duration::from_nanos(*ttl_nanos)));
            WireAnswer::Reserve(
                result
                    .map(|r| match r {
                        Reservation::Acquired(lease) => WireReservation::Acquired {
                            token: lease.token(),
                        },
                        Reservation::InFlight => WireReservation::InFlight,
                        Reservation::Pending {
                            lease,
                            broadcast,
                            claimant,
                        } => WireReservation::Pending {
                            token: lease.token(),
                            tx: broadcast.tx.as_str().to_owned(),
                            payer: broadcast.payer,
                            claimant: claimant.map(|c| c.as_str().to_owned()),
                        },
                        Reservation::Settled { outcome, claimant } => WireReservation::Settled {
                            outcome: from_outcome(&outcome),
                            claimant: claimant.map(|c| c.as_str().to_owned()),
                        },
                    })
                    .map_err(from_error),
            )
        }
        WireOp::Record {
            key,
            token,
            tx,
            payer,
        } => {
            let lease = Lease::new(SettlementKey::new(key.clone()), *token);
            let result = block_on(ledger.record_broadcast(&lease, &broadcast(tx, payer.as_ref())));
            WireAnswer::Unit(result.map_err(from_error))
        }
        WireOp::Complete {
            key,
            token,
            outcome,
        } => {
            let lease = Lease::new(SettlementKey::new(key.clone()), *token);
            let result = block_on(ledger.complete(&lease, &to_outcome(outcome)));
            WireAnswer::Complete(result.map(|c| c == Completion::Stored).map_err(from_error))
        }
        WireOp::Release { key, token } => {
            let lease = Lease::new(SettlementKey::new(key.clone()), *token);
            WireAnswer::Unit(block_on(ledger.release(&lease)).map_err(from_error))
        }
    }
}

/// A lease this worker holds (a holder's or a reconcile lease): the key,
/// the token, and the transaction it knows for the key.
#[derive(Clone, Debug)]
struct Held {
    key: String,
    token: u64,
    tx: Option<(String, Option<String>)>,
}

fn choose(rng: &mut SplitMix, spec: &Spec, worker: u64, step: u64, leases: &[Held]) -> WireOp {
    let key = format!("key-{}", rng.below(spec.keys));
    let roll = rng.below(100);
    let lease = rng.pick(leases);
    let payer = (rng.below(2) == 0).then(|| "0xpayer".to_owned());
    match (roll, lease) {
        (0..35, _) | (_, None) => {
            let claimants = [
                None,
                Some("A".to_owned()),
                Some("B".to_owned()),
                Some(format!("w{worker}")),
            ];
            let (low, high) = spec.ttl_ms;
            WireOp::Reserve {
                key,
                claimant: rng.pick(&claimants).flatten(),
                ttl_nanos: (low + rng.below(high - low + 1)) * 1_000_000,
            }
        }
        (35..60, Some(held)) => {
            let (tx, payer) = held
                .tx
                .clone()
                .filter(|_| rng.below(3) == 0)
                .unwrap_or_else(|| (format!("tx-{}-{worker}-{step}", held.key), payer));
            WireOp::Record {
                key: held.key,
                token: held.token,
                tx,
                payer,
            }
        }
        (60..82, Some(held)) => {
            let (tx, payer) = held
                .tx
                .clone()
                .unwrap_or_else(|| (format!("tx-{}-{worker}-{step}", held.key), payer));
            let outcome = if rng.below(3) == 0 {
                WireOutcome::Failed {
                    tx,
                    payer,
                    code: ErrorCode::InvalidTransactionState.as_str().to_owned(),
                    message: Some("reverted".to_owned()),
                }
            } else {
                WireOutcome::Confirmed {
                    tx,
                    payer,
                    amount: Some("1000".to_owned()),
                }
            };
            WireOp::Complete {
                key: held.key,
                token: held.token,
                outcome,
            }
        }
        (82..95, Some(held)) => WireOp::Release {
            key: held.key,
            token: held.token,
        },
        (_, Some(_)) => WireOp::Release {
            key,
            token: (1 << 62) + rng.below(1_000),
        },
    }
}

fn update(held: &mut Vec<Held>, op: &WireOp, answer: &WireAnswer) {
    match (op, answer) {
        (
            WireOp::Reserve { key, .. },
            WireAnswer::Reserve(Ok(WireReservation::Acquired { token })),
        ) => {
            held.push(Held {
                key: key.clone(),
                token: *token,
                tx: None,
            });
        }
        (
            WireOp::Reserve { key, .. },
            WireAnswer::Reserve(Ok(WireReservation::Pending {
                token, tx, payer, ..
            })),
        ) => {
            held.push(Held {
                key: key.clone(),
                token: *token,
                tx: Some((tx.clone(), payer.clone())),
            });
        }
        (
            WireOp::Record {
                key,
                token,
                tx,
                payer,
            },
            WireAnswer::Unit(Ok(())),
        ) => {
            for lease in held
                .iter_mut()
                .filter(|l| l.key == *key && l.token == *token)
            {
                lease.tx = Some((tx.clone(), payer.clone()));
            }
        }
        (
            WireOp::Record { key, token, .. }
            | WireOp::Complete { key, token, .. }
            | WireOp::Release { key, token },
            _,
        ) => held.retain(|l| !(l.key == *key && l.token == *token)),
        (WireOp::Reserve { .. }, _) => {}
    }
}

fn send(message: &Message) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "@r402 {}", serde_json::to_string(message).unwrap()).unwrap();
    out.flush().unwrap();
}

fn worker(spec: &Spec, worker: u64) {
    let clock = Arc::new(RecordingClock::new(spec.stall_us, spec.seed));
    let options = Options {
        busy_timeout: Duration::from_secs(60),
        ..Options::new(usize::MAX)
    };
    let ledger_clock: Arc<dyn Clock> = Arc::<RecordingClock>::clone(&clock);
    let ledger = SqliteLedger::open(&spec.path, options, ledger_clock).unwrap();
    let mut rng = SplitMix(spec.seed);
    let mut held = Vec::new();
    for step in 0..spec.ops {
        if rng.below(20) == 0 {
            block_on(ledger.sweep(8)).unwrap();
        }
        let op = choose(&mut rng, spec, worker, step, &held);
        send(&Message::Begin {
            op: op.clone(),
            wall_nanos: nanos(wall()),
        });
        let mut ack = String::new();
        if std::io::stdin().read_line(&mut ack).unwrap() == 0 {
            return;
        }
        let answer = perform(&ledger, &op);
        send(&Message::Done {
            answer: answer.clone(),
            at_nanos: nanos(clock.last()),
        });
        update(&mut held, &op, &answer);
    }
}

/// One worker process as the parent sees it: the call it announced last,
/// whether the parent killed it, and where its calls go.
struct Incarnation<'a> {
    child: Child,
    stdin: Option<ChildStdin>,
    open: Option<(WireOp, u64, u64)>,
    acked: bool,
    killed: bool,
    task: usize,
    epoch: Instant,
    calls: &'a Mutex<Vec<Call>>,
}

impl Incarnation<'_> {
    /// Timestamps an announced call, then acknowledges it, and kills the
    /// worker with probability `kill_per_mille` / 1000 after a random delay
    /// of up to 300 µs, about the length of one call: before, during or
    /// after its transaction.
    fn begin(&mut self, op: WireOp, wall_nanos: u64, rng: &mut SplitMix, kill_per_mille: u64) {
        self.open = Some((op, elapsed(self.epoch), wall_nanos));
        if self.killed {
            return;
        }
        ack(self.stdin.as_mut());
        self.acked = true;
        if rng.below(1_000) < kill_per_mille {
            let delay = Duration::from_micros(rng.below(300));
            #[allow(
                clippy::disallowed_methods,
                reason = "a synchronous test thread places the kill at a random point of the call"
            )]
            std::thread::sleep(delay);
            self.child.kill().unwrap();
            drop(self.stdin.take());
            self.killed = true;
        }
    }

    fn done(&mut self, answer: &WireAnswer, at_nanos: u64) {
        let end = elapsed(self.epoch);
        let (op, start, _) = self.open.take().unwrap();
        self.acked = false;
        self.calls.lock().unwrap().push(Call {
            start,
            end: Some(end),
            record: Record {
                task: self.task,
                at: from_nanos(at_nanos),
                event: event(&op, Some(answer)),
            },
        });
    }

    /// Waits for the process; a call it announced but never answered is
    /// recorded without an end. Returns whether there was one, and whether
    /// the worker was killed after it was acknowledged (inside the call).
    fn finish(mut self, worker: u64) -> (bool, bool) {
        self.child.wait().unwrap();
        let Some((op, start, wall_nanos)) = self.open.take() else {
            return (false, false);
        };
        assert!(
            self.killed,
            "worker {worker} exited in the middle of a call without being killed"
        );
        self.calls.lock().unwrap().push(Call {
            start,
            end: None,
            record: Record {
                task: self.task,
                at: from_nanos(wall_nanos),
                event: event(&op, None),
            },
        });
        (true, self.acked)
    }
}

/// Runs one worker to completion, restarting it after every kill with the
/// calls it has left, feeding its calls into `calls`; returns how many
/// times it was killed, and how many of those kills hit an acknowledged
/// call.
fn supervise(
    spec: &Spec,
    worker: u64,
    kill_per_mille: u64,
    epoch: Instant,
    calls: &Mutex<Vec<Call>>,
) -> (u64, u64) {
    let mut rng = SplitMix(spec.seed ^ 0xA5A5);
    let (mut kills, mut in_call) = (0, 0);
    let mut remaining = spec.ops;
    let mut incarnation = 0;
    while remaining > 0 {
        let process_spec = Spec {
            ops: remaining,
            seed: spec.seed.wrapping_add(incarnation),
            ..spec.clone()
        };
        let mut child = spawn(&process_spec, worker);
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut process = Incarnation {
            child,
            stdin,
            open: None,
            acked: false,
            killed: false,
            task: usize::try_from(worker * 1_000 + incarnation).unwrap(),
            epoch,
            calls,
        };
        for line in stdout.lines() {
            let line = line.unwrap();
            let Some((_, json)) = line.split_once("@r402 ") else {
                continue;
            };
            match serde_json::from_str::<Message>(json).unwrap() {
                Message::Begin { op, wall_nanos } => {
                    process.begin(op, wall_nanos, &mut rng, kill_per_mille);
                }
                Message::Done { answer, at_nanos } => {
                    process.done(&answer, at_nanos);
                    remaining -= 1;
                }
            }
        }
        let killed = process.killed;
        let (unanswered, inside) = process.finish(worker);
        remaining -= u64::from(unanswered);
        in_call += u64::from(inside);
        assert!(killed || remaining == 0, "worker {worker} stopped early");
        kills += u64::from(killed);
        incarnation += 1;
    }
    (kills, in_call)
}

fn elapsed(epoch: Instant) -> u64 {
    u64::try_from(epoch.elapsed().as_nanos()).unwrap()
}

fn ack(stdin: Option<&mut ChildStdin>) {
    if let Some(stdin) = stdin {
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }
}

fn spawn(spec: &Spec, worker: u64) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process_worker",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(WORKER_ENV, serde_json::to_string(&(spec, worker)).unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

/// The worker side: does nothing unless this process was spawned as a
/// worker.
#[test]
fn helper_process_worker() {
    let Ok(spec) = std::env::var(WORKER_ENV) else {
        return;
    };
    let (spec, id): (Spec, u64) = serde_json::from_str(&spec).unwrap();
    worker(&spec, id);
}

struct Run {
    calls: usize,
    unanswered: usize,
    kills: u64,
    in_call: u64,
}

fn round(processes: u64, ops: u64, kill_per_mille: u64, seed: u64) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let clock: Arc<dyn Clock> = Arc::new(RecordingClock::new(0, 0));
    drop(SqliteLedger::open(&path, Options::new(usize::MAX), clock).unwrap());
    let keys = if kill_per_mille > 0 {
        24
    } else {
        6 + processes
    };
    let ttl_ms = if kill_per_mille > 0 {
        (600_000, 600_000)
    } else {
        (5, 200)
    };
    let epoch = Instant::now();
    let calls = Mutex::new(Vec::new());
    let (kills, in_call) = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..processes)
            .map(|worker| {
                let spec = Spec {
                    path: path.to_str().unwrap().to_owned(),
                    seed: seed.wrapping_mul(31).wrapping_add(worker),
                    ops,
                    keys,
                    ttl_ms,
                    stall_us: if kill_per_mille > 0 { 400 } else { 0 },
                };
                let calls = &calls;
                scope.spawn(move || supervise(&spec, worker, kill_per_mille, epoch, calls))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .fold((0, 0), |(k, i), (kills, inside)| (k + kills, i + inside))
    });
    let mut calls = calls.into_inner().unwrap();
    let observer = Arc::new(RecordingClock::new(0, 0));
    let observer_clock: Arc<dyn Clock> = Arc::<RecordingClock>::clone(&observer);
    let ledger = SqliteLedger::open(&path, Options::new(usize::MAX), observer_clock).unwrap();
    for k in 0..keys {
        let op = WireOp::Reserve {
            key: format!("key-{k}"),
            claimant: None,
            ttl_nanos: 1,
        };
        let start = elapsed(epoch);
        let answer = perform(&ledger, &op);
        let end = elapsed(epoch);
        calls.push(Call {
            start,
            end: Some(end),
            record: Record {
                task: usize::MAX,
                at: observer.last(),
                event: event(&op, Some(&answer)),
            },
        });
    }
    drop(ledger);
    let integrity: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok", "seed {seed}");
    let unanswered = calls.iter().filter(|c| c.end.is_none()).count();
    if let Err(violation) = check(&calls) {
        panic!("seed {seed}: {violation:?}");
    }
    Run {
        calls: calls.len(),
        unanswered,
        kills,
        in_call,
    }
}

fn scenario(processes: u64, ops: u64, kill_per_mille: u64) {
    let ops = env_u64("R402_SQL_MP_OPS", ops);
    let rounds = env_u64("R402_SQL_MP_ROUNDS", 1);
    let base = env_u64("R402_SQL_MP_SEED", nanos(wall()));
    let started = Instant::now();
    let (mut calls, mut unanswered, mut kills, mut in_call) = (0, 0, 0, 0);
    for r in 0..rounds {
        let run = round(processes, ops, kill_per_mille, base.wrapping_add(r));
        calls += run.calls;
        unanswered += run.unanswered;
        kills += run.kills;
        in_call += run.in_call;
    }
    println!(
        "processes={processes} rounds={rounds} ops/worker={ops} kill/1000={kill_per_mille} seed={base}: \
         {calls} calls checked, {kills} kills ({in_call} inside an acknowledged call), \
         {unanswered} unanswered, {:.1} s",
        started.elapsed().as_secs_f64()
    );
}

/// req: SCHEME-EXACT-025
#[test]
fn two_processes_sharing_a_file_are_linearizable() {
    scenario(2, 1_000, 0);
}

/// req: SCHEME-EXACT-025
#[test]
fn eight_processes_sharing_a_file_are_linearizable() {
    scenario(8, 400, 0);
}

/// req: SCHEME-EXACT-025
#[test]
fn killed_and_restarted_processes_leave_only_committed_states() {
    scenario(2, 500, 20);
    scenario(8, 250, 20);
}
