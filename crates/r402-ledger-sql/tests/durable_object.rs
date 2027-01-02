//! The ledger through an in-test driver mirroring the Durable Object SQL
//! host: workerd's authorizer restrictions, text integer bindings and
//! results, closure transactions, and schema versions in hidden KV storage.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::excessive_nesting,
    clippy::items_after_statements,
    reason = "integration test scaffolding"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_executor::block_on;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::time::Clock;
use r402_ledger_sql::{Access, Connection, InlineLedger, Ledger, StorageFault, Value};
use r402_testkit::differential::{Summary, run, scenarios, schedules};
use r402_testkit::fake::FakeMechanism;
use r402_testkit::ledger_equivalence;
use rusqlite::hooks::{AuthAction, Authorization};
use rusqlite::{ErrorCode, OptionalExtension, params_from_iter};

const fn fault(error: &rusqlite::Error) -> StorageFault {
    match error {
        rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. } => {
            match error.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StorageFault::Busy,
                ErrorCode::ReadOnly => StorageFault::ReadOnly,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StorageFault::Corrupt,
                ErrorCode::DiskFull => StorageFault::DiskFull,
                ErrorCode::CannotOpen | ErrorCode::PermissionDenied => StorageFault::CannotOpen,
                ErrorCode::SystemIoFailure => StorageFault::Io,
                _ => StorageFault::Other,
            }
        }
        rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::Utf8Error(..)
        | rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::QueryReturnedNoRows => StorageFault::Malformed,
        _ => StorageFault::Other,
    }
}

fn reserved(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("_cf_") || lower.starts_with("__cf_")
}

const ALLOWED_FUNCTIONS: &[&str] = &[
    "abs",
    "changes",
    "char",
    "coalesce",
    "concat",
    "concat_ws",
    "format",
    "glob",
    "hex",
    "ifnull",
    "iif",
    "instr",
    "last_insert_rowid",
    "length",
    "like",
    "likelihood",
    "likely",
    "load_extension",
    "lower",
    "ltrim",
    "max_scalar",
    "min_scalar",
    "nullif",
    "octet_length",
    "printf",
    "quote",
    "random",
    "randomblob",
    "replace",
    "round",
    "rtrim",
    "sign",
    "soundex",
    "substr",
    "substring",
    "total_changes",
    "trim",
    "typeof",
    "unhex",
    "unicode",
    "unlikely",
    "upper",
    "zeroblob",
    "date",
    "time",
    "datetime",
    "julianday",
    "unixepoch",
    "strftime",
    "timediff",
    "current_date",
    "current_time",
    "current_timestamp",
    "avg",
    "count",
    "group_concat",
    "max",
    "min",
    "string_agg",
    "sum",
    "total",
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "ceil",
    "cos",
    "cosh",
    "degrees",
    "exp",
    "floor",
    "ln",
    "log",
    "log2",
    "mod",
    "pi",
    "pow",
    "radians",
    "sin",
    "sinh",
    "sqrt",
    "tan",
    "tanh",
    "trunc",
    "json",
    "jsonb",
    "json_array",
    "jsonb_array",
    "json_array_length",
    "json_extract",
    "jsonb_extract",
    "->",
    "->>",
    "json_insert",
    "jsonb_insert",
    "json_object",
    "jsonb_object",
    "json_patch",
    "jsonb_patch",
    "json_remove",
    "jsonb_remove",
    "json_replace",
    "jsonb_replace",
    "json_set",
    "jsonb_set",
    "json_type",
    "json_valid",
    "json_quote",
    "json_group_array",
    "jsonb_group_array",
    "json_group_object",
    "jsonb_group_object",
    "json_each",
    "json_tree",
    "match",
    "highlight",
    "bm25",
    "snippet",
    "rtreecheck",
    "sqlite_rename_column",
    "sqlite_rename_table",
    "sqlite_rename_test",
    "sqlite_drop_column",
    "sqlite_rename_quotefix",
];

fn allowed_function(name: &str) -> bool {
    ALLOWED_FUNCTIONS.contains(&name.to_ascii_lowercase().as_str())
}

fn boolean_pragma_value(value: &str) -> bool {
    let unquoted = value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .or_else(|| {
            value
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .unwrap_or(value)
        .to_ascii_lowercase();
    ["true", "false", "yes", "no", "on", "off", "1", "0"]
        .iter()
        .any(|allowed| unquoted.starts_with(allowed))
}

fn allowed_pragma(name: &str, value: Option<&str>) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "data_version" | "page_size" => value.is_none(),
        "case_sensitive_like"
        | "foreign_keys"
        | "defer_foreign_keys"
        | "ignore_check_constraints"
        | "legacy_alter_table"
        | "recursive_triggers"
        | "reverse_unordered_selects" => value.is_none_or(boolean_pragma_value),
        "foreign_key_check" => value.is_none_or(|object| !reserved(object)),
        "foreign_key_list" | "index_info" | "index_list" | "index_xinfo" => {
            value.is_some_and(|object| !reserved(object))
        }
        "quick_check" => {
            value.is_none_or(|object| object.parse::<u32>().is_ok() || !reserved(object))
        }
        "optimize" => value.is_none_or(|number| number.parse::<i32>().is_ok()),
        "table_list" => true,
        "table_info" | "table_xinfo" => value.is_some_and(|object| !reserved(object)),
        _ => false,
    }
}

fn workerd_authorizer(action: AuthAction<'_>) -> Authorization {
    use rusqlite::hooks::AuthAction as A;
    let object_reserved = match action {
        A::CreateTable { table_name }
        | A::CreateTempTable { table_name }
        | A::Delete { table_name }
        | A::DropTable { table_name }
        | A::DropTempTable { table_name }
        | A::Insert { table_name }
        | A::AlterTable { table_name, .. }
        | A::Read { table_name, .. }
        | A::Update { table_name, .. } => reserved(table_name),
        A::CreateView { view_name } | A::DropView { view_name } => reserved(view_name),
        A::Reindex { index_name } => reserved(index_name),
        A::CreateTrigger {
            trigger_name,
            table_name,
        }
        | A::DropTrigger {
            trigger_name,
            table_name,
        } => reserved(trigger_name) || reserved(table_name),
        A::CreateIndex {
            index_name,
            table_name,
        }
        | A::DropIndex {
            index_name,
            table_name,
        }
        | A::DropTempIndex {
            index_name,
            table_name,
        } => reserved(index_name) || reserved(table_name),
        _ => false,
    };
    if object_reserved {
        return Authorization::Deny;
    }
    if let A::CreateVtable {
        table_name,
        module_name,
    }
    | A::DropVtable {
        table_name,
        module_name,
    } = action
    {
        let module = module_name.to_ascii_lowercase();
        let supported = matches!(
            module.as_str(),
            "fts5" | "fts5vocab" | "rtree" | "rtree_i32"
        );
        return if supported && !reserved(table_name) {
            Authorization::Allow
        } else {
            Authorization::Deny
        };
    }
    match action {
        A::Transaction { .. }
        | A::Savepoint { .. }
        | A::Attach { .. }
        | A::Detach { .. }
        | A::CreateTempIndex { .. }
        | A::CreateTempTable { .. }
        | A::CreateTempTrigger { .. }
        | A::CreateTempView { .. }
        | A::DropTempIndex { .. }
        | A::DropTempTable { .. }
        | A::DropTempTrigger { .. }
        | A::DropTempView { .. }
        | A::Unknown { .. } => Authorization::Deny,
        A::Pragma {
            pragma_name,
            pragma_value,
        } if !allowed_pragma(pragma_name, pragma_value) => Authorization::Deny,
        A::Function { function_name } if !allowed_function(function_name) => Authorization::Deny,
        _ => Authorization::Allow,
    }
}

struct DoConnection {
    conn: rusqlite::Connection,
    bypass: Arc<AtomicBool>,
}

impl DoConnection {
    fn open(path: &Path) -> Self {
        Self::configure(rusqlite::Connection::open(path).unwrap())
    }

    fn open_in_memory() -> Self {
        Self::configure(rusqlite::Connection::open_in_memory().unwrap())
    }

    fn configure(mut conn: rusqlite::Connection) -> Self {
        let bypass = Arc::new(AtomicBool::new(false));
        let authorizer_bypass = Arc::clone(&bypass);
        conn.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
            if authorizer_bypass.load(Ordering::SeqCst) {
                Authorization::Allow
            } else {
                workerd_authorizer(context.action)
            }
        }))
        .unwrap();
        let mut this = Self { conn, bypass };
        this.internal(|db| {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS _cf_KV (key TEXT NOT NULL PRIMARY KEY, value TEXT) WITHOUT ROWID",
            )?;
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS __miniflare_do_name (id INTEGER PRIMARY KEY, name TEXT)",
            )
        })
        .unwrap();
        this
    }

    fn internal<T>(
        &mut self,
        body: impl FnOnce(&mut rusqlite::Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, StorageFault> {
        self.bypass.store(true, Ordering::SeqCst);
        let answer = body(&mut self.conn);
        self.bypass.store(false, Ordering::SeqCst);
        answer.map_err(|error| fault(&error))
    }
}

fn parameters(params: &[Value<'_>]) -> Vec<rusqlite::types::Value> {
    params
        .iter()
        .map(|value| match value {
            Value::Null => rusqlite::types::Value::Null,
            Value::Integer(value) => rusqlite::types::Value::Text(value.to_string()),
            Value::Text(value) => rusqlite::types::Value::Text((*value).to_owned()),
        })
        .collect()
}

fn reject_named(statement: &rusqlite::Statement<'_>) -> Result<(), StorageFault> {
    for index in 1..=statement.parameter_count() {
        if statement.parameter_name(index).is_some() {
            return Err(StorageFault::Malformed);
        }
    }
    Ok(())
}

impl Connection for DoConnection {
    fn execute(&mut self, sql: &str, params: &[Value<'_>]) -> Result<usize, StorageFault> {
        let params = parameters(params);
        let mut statement = self.conn.prepare(sql).map_err(|error| fault(&error))?;
        reject_named(&statement)?;
        statement
            .execute(params_from_iter(params.iter()))
            .map_err(|error| fault(&error))?;
        drop(statement);
        let rows = self
            .internal(|conn| conn.query_row("SELECT changes()", [], |row| row.get::<_, i64>(0)))?;
        usize::try_from(rows).map_err(|_| StorageFault::Malformed)
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[Value<'_>],
    ) -> Result<Vec<Vec<Option<String>>>, StorageFault> {
        let params = parameters(params);
        let mut statement = self.conn.prepare(sql).map_err(|error| fault(&error))?;
        reject_named(&statement)?;
        let columns = statement.column_count();
        statement
            .query_map(params_from_iter(params.iter()), |row| {
                let mut values = Vec::with_capacity(columns);
                for index in 0..columns {
                    values.push(row.get::<_, Option<String>>(index)?);
                }
                Ok(values)
            })
            .map_err(|error| fault(&error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| fault(&error))
    }

    fn transaction<T>(
        &mut self,
        _access: Access,
        body: impl FnOnce(&mut Self) -> Result<T, StorageFault>,
    ) -> Result<T, StorageFault> {
        self.internal(|conn| conn.execute_batch("BEGIN IMMEDIATE"))?;
        match body(self) {
            Ok(answer) => {
                if let Err(fault) = self.internal(|conn| conn.execute_batch("COMMIT")) {
                    let _rollback = self.internal(|conn| conn.execute_batch("ROLLBACK"));
                    return Err(fault);
                }
                Ok(answer)
            }
            Err(error) => {
                if self.internal(|db| db.execute_batch("ROLLBACK")).is_err() {
                    return Err(error);
                }
                Err(error)
            }
        }
    }

    fn schema_version(&mut self) -> Result<i32, StorageFault> {
        let version = self.internal(|conn| {
            conn.query_row(
                "SELECT value FROM _cf_KV WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
        });
        match version {
            Ok(Some(Some(text))) => text.parse().map_err(|_| StorageFault::Malformed),
            Ok(Some(None)) => Err(StorageFault::Malformed),
            Ok(None) => Ok(0),
            Err(fault) => Err(fault),
        }
    }

    fn set_schema_version(&mut self, version: i32) -> Result<(), StorageFault> {
        self.internal(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO _cf_KV (key, value) VALUES ('schema_version', ?1)",
                [version.to_string()],
            )
        })?;
        Ok(())
    }
}

fn make_with_capacity(
    path: &Path,
    capacity: usize,
    clock: Arc<dyn Clock>,
) -> InlineLedger<DoConnection> {
    InlineLedger::new(Ledger::open(DoConnection::open(path), capacity, clock).unwrap())
}

fn make_memory_with_capacity(capacity: usize, clock: Arc<dyn Clock>) -> InlineLedger<DoConnection> {
    InlineLedger::new(Ledger::open(DoConnection::open_in_memory(), capacity, clock).unwrap())
}

fn make(path: &Path, clock: Arc<dyn Clock>) -> InlineLedger<DoConnection> {
    make_with_capacity(path, 8, clock)
}

#[test]
fn durable_object_driver_passes_the_ledger_suite() {
    let dir = tempfile::tempdir().unwrap();
    let files = std::sync::atomic::AtomicUsize::new(0);
    let make = |clock| {
        let n = files.fetch_add(1, Ordering::SeqCst);
        make(&dir.path().join(format!("case-{n}.db")), clock)
    };
    block_on(r402_testkit::ledger_suite::ledger_suite(make, 8)).unwrap();
    assert_eq!(files.load(Ordering::SeqCst), 15, "one file per suite case");
}

fn equivalence_cases() -> u32 {
    std::env::var("R402_SQL_EQ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: equivalence_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn durable_object_and_memory_ledgers_answer_alike(ops in proptest::collection::vec(ledger_equivalence::op(), 1..60)) {
        ledger_equivalence::check(
            |clock| make_memory_with_capacity(3, clock),
            Some(&|ledger: &InlineLedger<DoConnection>, max| {
                let _ = block_on(ledger.sweep(max)).unwrap();
            }),
            &ops,
        );
    }
}

fn differential_cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000)
}

static TOTAL: std::sync::Mutex<Option<Summary>> = std::sync::Mutex::new(None);

proptest! {
    #![proptest_config(ProptestConfig {
        cases: differential_cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn driver_and_durable_object_ledger_match_the_model(scenario in scenarios(), schedule in schedules()) {
        let summary = run(
            &scenario,
            &schedule,
            |clock| make_memory_with_capacity(1024, clock),
            FakeMechanism::scripted,
        );
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => panic!("{error}\nscenario: {scenario:?}\nschedule: {schedule:?}"),
        };
        let mut total = TOTAL.lock().unwrap();
        total.get_or_insert_with(Summary::default).add(&summary);
    }
}

#[test]
fn zz_report_durable_object_coverage() {
    let started = std::time::Instant::now();
    driver_and_durable_object_ledger_match_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!(
        "durable-object differential coverage over {} schedules ({:.1} s): {total}",
        differential_cases(),
        started.elapsed().as_secs_f64()
    );
    assert!(
        total.missing().is_empty(),
        "no schedule produced these classes: {:?}",
        total.missing().iter().map(|c| c.name()).collect::<Vec<_>>()
    );
}

#[test]
fn workerd_restrictions_bite() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = DoConnection::open(&dir.path().join("ledger.db"));
    assert!(
        conn.query("SELECT 1", &[]).is_err(),
        "an uncast integer result is refused"
    );
    assert!(
        conn.execute("BEGIN", &[]).is_err(),
        "transaction SQL is refused"
    );
    assert!(
        conn.query("PRAGMA journal_mode", &[]).is_err(),
        "journal_mode is outside the pragma allowlist"
    );
    assert!(
        conn.query("PRAGMA user_version", &[]).is_err(),
        "user_version is outside the pragma allowlist"
    );
    assert!(
        conn.query("SELECT ?1", &[]).is_err(),
        "numbered parameters are refused"
    );
}

#[test]
fn native_and_durable_object_files_store_identical_rows() {
    use r402_core::settlement::{Broadcast, Reservation, SettlementKey, TxRef};
    use r402_core::time::UnixTime;
    use r402_testkit::time::ManualClock;

    let dir = tempfile::tempdir().unwrap();
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)));
    let mut native_ledger = Ledger::open(
        {
            let conn = rusqlite::Connection::open(dir.path().join("native.db")).unwrap();
            struct Native(rusqlite::Connection);
            impl Connection for Native {
                fn execute(
                    &mut self,
                    sql: &str,
                    params: &[Value<'_>],
                ) -> Result<usize, StorageFault> {
                    let params: Vec<rusqlite::types::Value> = params
                        .iter()
                        .map(|v| match v {
                            Value::Null => rusqlite::types::Value::Null,
                            Value::Integer(v) => rusqlite::types::Value::Integer(*v),
                            Value::Text(v) => rusqlite::types::Value::Text((*v).to_owned()),
                        })
                        .collect();
                    self.0
                        .execute(sql, params_from_iter(params.iter()))
                        .map_err(|error| fault(&error))
                }
                fn query(
                    &mut self,
                    sql: &str,
                    params: &[Value<'_>],
                ) -> Result<Vec<Vec<Option<String>>>, StorageFault> {
                    let params: Vec<rusqlite::types::Value> = params
                        .iter()
                        .map(|v| match v {
                            Value::Null => rusqlite::types::Value::Null,
                            Value::Integer(v) => rusqlite::types::Value::Integer(*v),
                            Value::Text(v) => rusqlite::types::Value::Text((*v).to_owned()),
                        })
                        .collect();
                    let mut statement = self.0.prepare(sql).map_err(|error| fault(&error))?;
                    let columns = statement.column_count();
                    statement
                        .query_map(params_from_iter(params.iter()), |row| {
                            let mut values = Vec::new();
                            for index in 0..columns {
                                values.push(row.get(index)?);
                            }
                            Ok(values)
                        })
                        .map_err(|error| fault(&error))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| fault(&error))
                }
                fn transaction<T>(
                    &mut self,
                    access: Access,
                    body: impl FnOnce(&mut Self) -> Result<T, StorageFault>,
                ) -> Result<T, StorageFault> {
                    self.0
                        .execute_batch(match access {
                            Access::Write => "BEGIN IMMEDIATE",
                            Access::Read => "BEGIN DEFERRED",
                        })
                        .map_err(|error| fault(&error))?;
                    match body(self) {
                        Ok(answer) => {
                            self.0
                                .execute_batch("COMMIT")
                                .map_err(|error| fault(&error))?;
                            Ok(answer)
                        }
                        Err(error) => {
                            drop(self.0.execute_batch("ROLLBACK"));
                            Err(error)
                        }
                    }
                }
                fn schema_version(&mut self) -> Result<i32, StorageFault> {
                    self.0
                        .pragma_query_value(None, "user_version", |row| row.get(0))
                        .map_err(|error| fault(&error))
                }
                fn set_schema_version(&mut self, version: i32) -> Result<(), StorageFault> {
                    self.0
                        .pragma_update(None, "user_version", version)
                        .map_err(|error| fault(&error))
                }
            }
            Native(conn)
        },
        8,
        Arc::clone(&clock),
    )
    .unwrap();
    let mut object_ledger =
        Ledger::open(DoConnection::open(&dir.path().join("object.db")), 8, clock).unwrap();
    let key = SettlementKey::new("eip155:8453/key/same");
    let broadcast = Broadcast {
        context: None,
        tx: TxRef::new("0xtx").unwrap(),
        payer: Some("0xpayer".to_owned()),
    };
    fn exercise<C: Connection>(ledger: &mut Ledger<C>, key: &SettlementKey, broadcast: &Broadcast) {
        let Reservation::Acquired(lease) =
            ledger.reserve(key, None, Duration::from_secs(300)).unwrap()
        else {
            panic!("reservation is acquired")
        };
        ledger.record_broadcast(&lease, broadcast).unwrap();
    }
    exercise(&mut native_ledger, &key, &broadcast);
    exercise(&mut object_ledger, &key, &broadcast);
    drop(native_ledger);
    drop(object_ledger);
    let rows = |path: &Path| {
        let conn = rusqlite::Connection::open(path).unwrap();
        let settlements: Vec<String> = conn
            .prepare(
                "SELECT quote(key), quote(holder), quote(reconcile), quote(claimant), quote(state), quote(tx), quote(payer), quote(context), quote(outcome), quote(expires), quote(since), typeof(expires), typeof(since) FROM settlements ORDER BY key",
            )
            .unwrap()
            .query_map([], |row| {
                let mut parts = Vec::new();
                for index in 0..row.as_ref().column_count() { parts.push(row.get::<_, String>(index)?); }
                Ok(parts.join(","))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let counters: String = conn
            .query_row("SELECT quote(id), quote(next_token), quote(rows), typeof(next_token), typeof(rows) FROM ledger", [], |row| {
                let mut parts = Vec::new();
                for index in 0..5 { parts.push(row.get::<_, String>(index)?); }
                Ok(parts.join(","))
            })
            .unwrap();
        (settlements, counters)
    };
    let objects = |path: &Path| {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.prepare(concat!(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema ",
            "WHERE name IN ('ledger', 'settlements', 'settlements_by_expiry') ",
            "OR tbl_name IN ('ledger', 'settlements') ORDER BY name",
        ))
        .unwrap()
        .query_map([], |row| {
            Ok(vec![
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ])
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    assert_eq!(
        rows(&dir.path().join("native.db")),
        rows(&dir.path().join("object.db")),
        "both drivers store integers as INTEGER and rows identically"
    );
    assert_eq!(
        objects(&dir.path().join("native.db")),
        objects(&dir.path().join("object.db")),
        "both drivers store the same ledger-owned schema objects"
    );
}
