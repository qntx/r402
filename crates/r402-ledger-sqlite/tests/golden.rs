//! The stored format of schema version 3 is frozen: the schema text, the
//! columns of every row state, the refusal of a version-1 file written
//! from the committed fixture, and the decoder's refusals.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration tests")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::clone_on_ref_ptr,
    reason = "test assertions"
)]

use std::sync::Arc;
use std::time::Duration;

use futures_executor::block_on;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Reservation, SettledOutcome, SettlementKey,
    SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sql::format::{Columns, FormatError, Row, SCHEMA_VERSION};
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::time::ManualClock;
use rusqlite::Connection;

const T0: u64 = 1_700_000_000;
const NANOS: i64 = 1_000_000_000;

fn clock(secs: u64) -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(UnixTime::from_secs(secs)))
}

fn broadcast(tx: &str, payer: Option<&str>) -> Broadcast {
    Broadcast {
        context: None,
        tx: TxRef::new(tx).unwrap(),
        payer: payer.map(str::to_owned),
    }
}

fn confirmed() -> SettledOutcome {
    SettledOutcome::Confirmed {
        broadcast: broadcast("0xconfirmed", Some("0xpayer")),
        amount: Some("1000".parse().unwrap()),
    }
}

fn failed() -> SettledOutcome {
    SettledOutcome::Failed {
        finalized: false,
        broadcast: broadcast("0xfailed", None),
        rejection: Rejection::new(&ErrorCode::InvalidTransactionState)
            .with_message("execution reverted")
            .with_payer("0xpayer"),
    }
}

fn columns(key: &str, holder: i64, claimant: Option<&str>, state: i64, ttl: i64) -> Columns {
    Columns {
        key: key.to_owned(),
        holder,
        reconcile: holder + 1,
        claimant: claimant.map(str::to_owned),
        state,
        tx: None,
        payer: None,
        outcome: None,
        context: None,
        expires: i64::try_from(T0).unwrap() * NANOS + ttl * NANOS,
        since: i64::try_from(T0).unwrap() * NANOS,
    }
}

fn since(c: Columns, secs: i64) -> Columns {
    Columns {
        since: (i64::try_from(T0).unwrap() + secs) * NANOS,
        ..c
    }
}

const CONFIRMED_JSON: &str = r#"{"v":1,"result":"confirmed","amount":"1000"}"#;
const FAILED_JSON: &str = r#"{"v":1,"result":"failed","code":"invalid_transaction_state","message":"execution reverted","payer":"0xpayer"}"#;

fn golden_rows() -> Vec<Columns> {
    vec![
        since(
            Columns {
                tx: Some("0xconfirmed".to_owned()),
                payer: Some("0xpayer".to_owned()),
                outcome: Some(CONFIRMED_JSON.to_owned()),
                ..columns("golden/confirmed", 4, Some("request-1"), 2, 300)
            },
            10,
        ),
        since(
            Columns {
                tx: Some("0xfailed".to_owned()),
                outcome: Some(FAILED_JSON.to_owned()),
                ..columns("golden/failed", 6, None, 2, 300)
            },
            20,
        ),
        since(
            Columns {
                tx: Some("0xpending".to_owned()),
                payer: Some("0xpayer".to_owned()),
                ..columns("golden/pending", 2, None, 1, 120)
            },
            5,
        ),
        columns("golden/reserved", 0, Some("A"), 0, 60),
    ]
}

fn stored_rows(conn: &Connection) -> Vec<Columns> {
    let mut statement = conn
        .prepare("SELECT key, holder, reconcile, claimant, state, tx, payer, outcome, expires, since, context FROM settlements ORDER BY key")
        .unwrap();
    statement
        .query_map([], |r| {
            Ok(Columns {
                key: r.get(0)?,
                holder: r.get(1)?,
                reconcile: r.get(2)?,
                claimant: r.get(3)?,
                state: r.get(4)?,
                tx: r.get(5)?,
                payer: r.get(6)?,
                outcome: r.get(7)?,
                expires: r.get(8)?,
                since: r.get(9)?,
                context: r.get(10)?,
            })
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn schema(conn: &Connection) -> Vec<(String, String, Option<String>)> {
    let mut statement = conn
        .prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY name")
        .unwrap();
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn rows_are_stored_in_the_documented_format() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let manual = Arc::new(ManualClock::new(UnixTime::from_secs(T0)));
    let ledger_clock: Arc<dyn Clock> = manual.clone();
    let ledger = SqliteLedger::open(&path, Options::new(16), ledger_clock).unwrap();
    let key = |name: &str| SettlementKey::new(format!("golden/{name}"));
    let acquire = |name: &str, claimant: Option<&str>, ttl: u64| {
        let claimant = claimant.map(|c| ClaimantKey::new(c).unwrap());
        match block_on(ledger.reserve(&key(name), claimant.as_ref(), Duration::from_secs(ttl))) {
            Ok(Reservation::Acquired(lease)) => lease,
            other => panic!("{other:?}"),
        }
    };
    acquire("reserved", Some("A"), 60);
    let pending = acquire("pending", None, 120);
    let lease = acquire("confirmed", Some("request-1"), 300);
    let rejected = acquire("failed", None, 300);
    manual.advance(Duration::from_secs(5));
    block_on(ledger.record_broadcast(&pending, &broadcast("0xpending", Some("0xpayer")))).unwrap();
    manual.advance(Duration::from_secs(5));
    assert_eq!(
        block_on(ledger.complete(&lease, &confirmed())),
        Ok(Completion::Stored)
    );
    manual.advance(Duration::from_secs(5));
    block_on(ledger.record_broadcast(&rejected, &broadcast("0xfailed", None))).unwrap();
    manual.advance(Duration::from_secs(5));
    assert_eq!(
        block_on(ledger.complete(&rejected, &failed())),
        Ok(Completion::Stored)
    );

    let conn = Connection::open(&path).unwrap();
    assert_eq!(stored_rows(&conn), golden_rows());
    let counters: (i64, i64) = conn
        .query_row("SELECT next_token, rows FROM ledger", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(counters, (8, 4), "next token and row count");
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 3);
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    assert_eq!(schema(&conn), golden_schema());
}

fn golden_schema() -> Vec<(String, String, Option<String>)> {
    GOLDEN_SCHEMA
        .iter()
        .map(|(kind, name, sql)| {
            (
                (*kind).to_owned(),
                (*name).to_owned(),
                sql.map(str::to_owned),
            )
        })
        .collect()
}

const GOLDEN_SCHEMA: &[(&str, &str, Option<&str>)] = &[
    (
        "table",
        "ledger",
        Some(
            "CREATE TABLE ledger (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 0),
    next_token INTEGER NOT NULL,
    rows       INTEGER NOT NULL
) STRICT",
        ),
    ),
    (
        "table",
        "settlements",
        Some(
            "CREATE TABLE settlements (
    key       TEXT    NOT NULL PRIMARY KEY,
    holder    INTEGER NOT NULL,
    reconcile INTEGER NOT NULL,
    claimant  TEXT,
    state     INTEGER NOT NULL,
    tx        TEXT,
    payer     TEXT,
    context   TEXT,
    outcome   TEXT,
    expires   INTEGER NOT NULL,
    since     INTEGER NOT NULL
) STRICT, WITHOUT ROWID",
        ),
    ),
    (
        "index",
        "settlements_by_expiry",
        Some("CREATE INDEX settlements_by_expiry ON settlements (expires)"),
    ),
];

#[test]
fn a_version_one_file_from_the_fixture_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(include_str!("fixtures/v1.sql"))
        .unwrap();
    let opened = SqliteLedger::open(&path, Options::new(16), clock(T0 + 10));
    assert!(
        matches!(
            opened,
            Err(r402_ledger_sqlite::OpenError::UnsupportedVersion(1))
        ),
        "a foreign schema version is refused, got {opened:?}"
    );
}

fn altered(base: Columns, change: impl FnOnce(&mut Columns)) -> Columns {
    let mut columns = base;
    change(&mut columns);
    columns
}

fn settled() -> Columns {
    golden_rows().into_iter().next().unwrap()
}

fn malformed_columns() -> Vec<(Columns, FormatError)> {
    let reserved = golden_rows().into_iter().last().unwrap();
    let pending = golden_rows().into_iter().nth(2).unwrap();
    let some = |value: &str| Some(value.to_owned());
    vec![
        (altered(settled(), |c| c.holder = -1), FormatError::Tokens),
        (
            altered(settled(), |c| c.reconcile = -1),
            FormatError::Tokens,
        ),
        (altered(settled(), |c| c.reconcile = 4), FormatError::Tokens),
        (altered(settled(), |c| c.expires = -1), FormatError::Expiry),
        (altered(settled(), |c| c.since = -1), FormatError::Since),
        (altered(settled(), |c| c.state = 3), FormatError::Columns),
        (altered(settled(), |c| c.state = 4), FormatError::State),
        (altered(settled(), |c| c.state = -1), FormatError::State),
        (
            altered(reserved.clone(), |c| c.tx = some("0x")),
            FormatError::Columns,
        ),
        (
            altered(reserved, |c| c.payer = some("0x")),
            FormatError::Columns,
        ),
        (
            altered(pending.clone(), |c| c.tx = None),
            FormatError::Columns,
        ),
        (
            altered(pending, |c| c.outcome = some(CONFIRMED_JSON)),
            FormatError::Columns,
        ),
        (
            altered(settled(), |c| c.outcome = None),
            FormatError::Columns,
        ),
        (altered(settled(), |c| c.tx = None), FormatError::Columns),
        (
            altered(settled(), |c| c.claimant = some("")),
            FormatError::Claimant,
        ),
        (
            altered(settled(), |c| c.claimant = some("a b")),
            FormatError::Claimant,
        ),
        (
            altered(settled(), |c| c.tx = some("")),
            FormatError::Transaction,
        ),
        (
            altered(settled(), |c| c.tx = Some("x".repeat(513))),
            FormatError::Transaction,
        ),
    ]
}

fn malformed_outcomes() -> Vec<(&'static str, FormatError)> {
    vec![
        ("{", FormatError::Outcome),
        (
            r#"{"v":2,"result":"confirmed"}"#,
            FormatError::OutcomeVersion,
        ),
        (
            r#"{"v":1,"result":"confirmed","extra":1}"#,
            FormatError::Outcome,
        ),
        (r#"{"v":1,"result":"pending"}"#, FormatError::Outcome),
        (
            r#"{"v":1,"result":"confirmed","code":"x"}"#,
            FormatError::Outcome,
        ),
        (
            r#"{"v":1,"result":"confirmed","amount":"1e3"}"#,
            FormatError::Outcome,
        ),
        (r#"{"v":1,"result":"failed"}"#, FormatError::Outcome),
        (
            r#"{"v":1,"result":"failed","code":"Bad"}"#,
            FormatError::Outcome,
        ),
        (
            r#"{"v":1,"result":"failed","code":"x","amount":"1"}"#,
            FormatError::Outcome,
        ),
        (
            r#"{"v":1, "result":"confirmed"}"#,
            FormatError::NotCanonical,
        ),
        (r#"{"result":"confirmed","v":1}"#, FormatError::NotCanonical),
        (
            r#"{"v":1,"result":"confirmed","amount":null}"#,
            FormatError::NotCanonical,
        ),
    ]
}

#[test]
fn columns_round_trip_and_malformed_columns_are_refused() {
    for columns in golden_rows() {
        let row = Row::decode(&columns).unwrap();
        assert_eq!(row.encode().unwrap(), columns);
    }
    for (columns, expected) in malformed_columns() {
        assert_eq!(Row::decode(&columns), Err(expected), "{columns:?}");
    }
    for (json, expected) in malformed_outcomes() {
        let columns = altered(settled(), |c| c.outcome = Some(json.to_owned()));
        assert_eq!(Row::decode(&columns), Err(expected), "{json}");
    }
    let too_long = altered(settled(), |c| c.outcome = Some(" ".repeat(64 * 1024 + 1)));
    assert_eq!(Row::decode(&too_long), Err(FormatError::OutcomeTooLong));
    let unstorable = Row {
        state: r402_ledger_sql::format::RowState::Settled(SettledOutcome::Failed {
            finalized: false,
            broadcast: broadcast("0xtx", None),
            rejection: Rejection::new(&ErrorCode::InvalidTransactionState)
                .with_message("x".repeat(64 * 1024)),
        }),
        ..Row::decode(&settled()).unwrap()
    };
    assert_eq!(unstorable.encode(), Err(FormatError::OutcomeTooLong));
    let tokens = Row {
        holder: u64::MAX,
        ..Row::decode(&settled()).unwrap()
    };
    assert_eq!(tokens.encode(), Err(FormatError::Tokens));
}
