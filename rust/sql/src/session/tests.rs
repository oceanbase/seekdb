// Copyright (c) 2025 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use error::transaction::Failure as TxFailure;
use super::{RowStore, Session};
use engine::{Error, StorageDirectory};
use kv_api::Store;
use kv::KVStore;
use ::sql_types::postgres::builtins::procedure;
use sql_types::{SqlType, Oid};
use values::ScalarValue;
use std::path::Path;
use std::sync::Arc;
use variables::instance::Config;

mod language;
mod optimizer;
mod parallel;
mod plpgsql;
mod simple_case;
mod stored_query;

pub(super) struct Instance {
    pub main: RowStore,
    pub kv: KVStore,
}

impl Instance {
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::open_directory(path, true)
    }

    pub fn open_existing(path: &Path) -> Result<Self, Error> {
        Self::open_directory(path, false)
    }

    fn open_directory(path: &Path, create: bool) -> Result<Self, Error> {
        let languages = crate::LanguageRegistry::new(Some(&::plpgsql::Handler), &[]).unwrap();
        Self::with_languages(path, create, languages)
    }

    fn with_languages(
        path: &Path,
        create: bool,
        languages: crate::LanguageRegistry,
    ) -> Result<Self, Error> {
        let directory = StorageDirectory::open(path, create)?;
        let kv = if directory.can_create_metadata() {
            KVStore::open(path.join("kv"))
        } else {
            KVStore::open_existing(path.join("kv"))
        }
        .map_err(kv_api::Error::from)?;
        let main = RowStore::from_directory(directory, Store::new(kv.clone()), languages)?;
        catalog::ClusterCatalog.initialize(main.engine().as_ref()).map_err(|e| Error::Io(std::io::Error::other(format!("{e:?}"))))?;
        Ok(Self { main, kv })
    }
}

pub(super) fn run_ddl<T>(
    engine: &engine::DatabaseStore,
    statement: impl FnOnce(::ddl::Ddl<engine::CatalogTransaction<'_>>) -> Result<T, error::Error>,
) -> Result<T, error::Error> {
    run_in(engine, database(engine), statement)
}

pub(super) fn database(engine: &engine::DatabaseStore) -> catalog::DatabaseCatalog<'_> {
    catalog::ClusterCatalog.database(&engine.snapshot(None).unwrap(), catalog::DEFAULT_DATABASE).unwrap()
}

pub(super) fn run_in<T>(
    engine: &engine::DatabaseStore,
    catalog: catalog::DatabaseCatalog<'_>,
    statement: impl FnOnce(::ddl::Ddl<engine::CatalogTransaction<'_>>) -> Result<T, error::Error>,
) -> Result<T, error::Error> {
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    match statement(::ddl::test_support::in_transaction(catalog, engine.catalog_transaction(&tx))) {
        Ok(value) => {
            engine.commit(&tx)?;
            Ok(value)
        }
        Err(error) => {
            engine.abort(&tx)?;
            Err(error)
        }
    }
}

pub(super) fn query(session: &mut Session, sql: &str) -> Result<Vec<Vec<ScalarValue>>, error::Error> {
    let mut rows = Vec::new();
    session.query(sql.as_bytes(), None, false, |_, batch, _| {
        rows.extend(batch);
        Ok(())
    })?;
    Ok(rows)
}

#[test]
fn explain_query_id_is_a_verbose_statement_property() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    let mut explain = |sql: &str| {
        query(&mut session, sql).unwrap().into_iter().map(|row| {
            String::from_utf8(row[0].as_bytes().unwrap().unwrap().to_vec()).unwrap()
        }).collect::<Vec<_>>()
    };
    for mode in ["off", "auto"] {
        explain(&format!("SET compute_query_id = {mode}"));
        let lines = explain("EXPLAIN (VERBOSE, COSTS OFF) SELECT 1");
        assert_eq!(lines, ["Result", "  Output: 1"], "{mode}");
    }
    explain("SET compute_query_id = on");
    assert_eq!(explain("EXPLAIN (COSTS OFF) SELECT 1"), ["Result"]);
    explain("SET enable_seqscan = off");
    let lines = explain("EXPLAIN (VERBOSE, SETTINGS, MEMORY, SUMMARY) SELECT 1");
    let settings = lines.iter().position(|line| line.starts_with("Settings:")).unwrap();
    let label = &lines[settings + 1];
    let id: i64 = label.strip_prefix("Query Identifier: ").unwrap().parse().unwrap();
    assert_ne!(id, 0);
    assert_eq!(lines[settings + 2], "Planning:");

    let json = explain("EXPLAIN (VERBOSE, ANALYZE, FORMAT JSON) SELECT 22");
    let json: serde_json::Value = serde_json::from_str(&json[0]).unwrap();
    assert_eq!(json[0]["Query Identifier"].as_i64(), Some(id));
    assert!(json[0]["Plan"].get("Query Identifier").is_none());
    let yaml = explain("EXPLAIN (VERBOSE, FORMAT YAML) SELECT 33");
    assert!(yaml[0].ends_with(&format!("\n  {label}")));

    explain("CREATE TABLE items(k int)");
    explain("CREATE TABLE incoming(k int)");
    explain("PREPARE lookup(int) AS SELECT * FROM items WHERE k = $1");
    explain("PREPARE remove_item(int) AS DELETE FROM items WHERE k = $1");
    let mut identifier = |sql: &str| {
        let lines = explain(sql);
        let mut ids = lines.iter().filter_map(|line| line.strip_prefix("Query Identifier: "));
        let id = ids.next().unwrap().parse::<i64>().unwrap();
        assert_eq!(ids.next(), None, "{sql}");
        id
    };
    let lookup = identifier("EXPLAIN (VERBOSE) EXECUTE lookup(1)");
    assert_eq!(identifier("EXPLAIN (VERBOSE, ANALYZE) EXECUTE lookup(2)"), lookup);
    assert_eq!(identifier("EXPLAIN (VERBOSE) CREATE TABLE saved AS EXECUTE lookup(3)"), lookup);
    let delete = identifier("EXPLAIN (VERBOSE) EXECUTE remove_item(1)");
    assert_ne!(delete, lookup);
    assert_eq!(identifier("EXPLAIN (VERBOSE, ANALYZE) EXECUTE remove_item(2)"), delete);
    let merge = "MERGE INTO items t USING incoming s ON t.k=s.k WHEN MATCHED THEN DO NOTHING";
    let planned = identifier(&format!("EXPLAIN (VERBOSE) {merge}"));
    assert_eq!(identifier(&format!("EXPLAIN (VERBOSE, ANALYZE) {merge}")), planned);
}

#[test]
fn explain_serializes_only_the_final_write_output() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ENCODED: AtomicUsize = AtomicUsize::new(0);

    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let instance = Instance::open(dir.path()).unwrap();
    let mut session = Session::new(instance.main, config, || false, 1).with_row_serializer(|_, _, _| {
        Ok(Box::new(|_, _, _| {
            ENCODED.fetch_add(1, Ordering::Relaxed);
            Ok(10)
        }))
    });
    for statement in [
        "CREATE TEMP TABLE journal (seq int GENERATED ALWAYS AS IDENTITY)",
        "CREATE TEMP TABLE receipts (num int GENERATED ALWAYS AS IDENTITY)",
        "CREATE TEMP VIEW receipt_input AS SELECT * FROM receipts",
    ] {
        query(&mut session, statement).unwrap();
    }
    let command = "EXPLAIN (ANALYZE, SERIALIZE)
        WITH logged AS (INSERT INTO journal DEFAULT VALUES RETURNING seq)
        INSERT INTO receipt_input DEFAULT VALUES";
    query(&mut session, &format!("{command} RETURNING num")).unwrap();
    assert_eq!(ENCODED.swap(0, Ordering::Relaxed), 1);
    query(&mut session, command).unwrap();
    assert_eq!(ENCODED.load(Ordering::Relaxed), 0);
    assert_eq!(query(&mut session, "SELECT seq FROM journal").unwrap().len(), 2);
}

#[test]
fn operator_statistics_honor_the_readers_acl_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    {
        let instance = Instance::open(dir.path()).unwrap();
        let mut session = Session::new(instance.main, config.clone(), || false, 1);
        for sql in [
            "CREATE ROLE column_reader",
            "CREATE TABLE distances AS SELECT x AS a, 501 - x AS b FROM generate_series(1,500) x",
            "CREATE INDEX ON distances(a)",
            "CREATE INDEX ON distances(abs(a))",
            "ANALYZE distances",
            "CREATE FUNCTION closer(integer,integer) RETURNS boolean AS 'int4lt' LANGUAGE internal IMMUTABLE STRICT",
            "CREATE OPERATOR <<< (procedure = closer, leftarg = integer, rightarg = integer, restrict = scalarltsel)",
            "CREATE VIEW nearest AS SELECT * FROM distances WHERE b <<< 5",
            "GRANT SELECT(a,b) ON distances TO column_reader",
            "GRANT SELECT ON nearest TO column_reader",
        ] {
            query(&mut session, sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
    }
    let instance = Instance::open_existing(dir.path()).unwrap();
    let mut session = Session::new(instance.main, config, || false, 1);
    let sql = "SELECT * FROM distances x, distances y WHERE x.a=y.b AND abs(y.a) <<< 5";
    let explain = format!("EXPLAIN (COSTS OFF) {sql}");
    let first = |session: &mut Session, stmt: &str| {
        query(session, stmt).unwrap()[0][0].as_bytes().unwrap().unwrap().to_vec()
    };
    assert_eq!(first(&mut session, &explain), b"Nested Loop");
    let mut expected = query(&mut session, sql).unwrap();
    assert_eq!(expected.len(), 4);
    expected.sort_by_key(|row| row[0].as_i64().unwrap());
    query(&mut session, "SET ROLE column_reader").unwrap();
    assert_eq!(first(&mut session, &explain), b"Hash Join");
    let mut actual = query(&mut session, sql).unwrap();
    actual.sort_by_key(|row| row[0].as_i64().unwrap());
    assert_eq!(actual, expected);
    assert_eq!(first(&mut session,
        "EXPLAIN (COSTS OFF) SELECT * FROM nearest x, nearest y WHERE x.a=y.b"), b"Nested Loop");
}

#[test]
fn materialized_view_refresh_replaces_rows_atomically_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    {
        let instance = Instance::open(dir.path()).unwrap();
        let mut session = Session::new(instance.main, config.clone(), || false, 1);
        query(&mut session, "CREATE TABLE divisors(i int)").unwrap();
        query(&mut session, "INSERT INTO divisors VALUES(2)").unwrap();
        query(&mut session, "CREATE MATERIALIZED VIEW ratios AS SELECT 8/i AS n FROM divisors").unwrap();
        query(&mut session, "UPDATE divisors SET i=0").unwrap();
    }
    let instance = Instance::open_existing(dir.path()).unwrap();
    let mut session = Session::new(instance.main, config, || false, 1);
    let refresh = "REFRESH MATERIALIZED VIEW ratios";
    let read = "SELECT n FROM ratios";
    let err = query(&mut session, refresh).unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state.code(), "22012");
    assert_eq!(query(&mut session, read).unwrap(), [vec![ScalarValue::integer(4)]]);
    query(&mut session, "UPDATE divisors SET i=4").unwrap();
    query(&mut session, refresh).unwrap();
    assert_eq!(query(&mut session, read).unwrap(), [vec![ScalarValue::integer(2)]]);
}

#[test]
fn policy_dependencies_survive_reopen_and_follow_their_table() {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    {
        let instance = Instance::open(dir.path()).unwrap();
        let mut s = Session::new(instance.main, config.clone(), || false, 1);
        query(&mut s, "CREATE TABLE notes(id int)").unwrap();
        query(&mut s, "CREATE POLICY visible ON notes USING (id > 0)").unwrap();
        assert!(query(&mut s, "CREATE POLICY visible ON notes USING (id > 1)").is_err());
    }
    let instance = Instance::open_existing(dir.path()).unwrap();
    let mut s = Session::new(instance.main, config, || false, 1);
    let lookup = "SELECT 1 FROM pg_policy WHERE polname='visible'";
    assert_eq!(query(&mut s, lookup).unwrap().len(), 1);
    query(&mut s, "DROP TABLE notes").unwrap();
    assert!(query(&mut s, lookup).unwrap().is_empty());
}

#[test]
fn conflict_checks_and_merge_actions_are_statement_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE TABLE stocks(k int UNIQUE, n int NOT NULL CHECK(n>0))",
        "INSERT INTO stocks VALUES(1,7)",
        "CREATE TABLE batches(k int, n int)",
        "INSERT INTO batches VALUES(1,8),(2,-1)",
    ] {
        query(&mut s, sql).unwrap();
    }
    let merge = "MERGE INTO stocks t USING batches s ON t.k=s.k WHEN MATCHED THEN UPDATE SET n=s.n WHEN NOT MATCHED THEN INSERT VALUES(k,n)";
    for sql in [
        "INSERT INTO stocks VALUES(1,-1) ON CONFLICT(k) DO UPDATE SET n=9",
        "INSERT INTO stocks(k) VALUES(1) ON CONFLICT(k) DO NOTHING",
        merge,
    ] {
        assert!(query(&mut s, sql).is_err(), "{sql}");
        assert_eq!(query(&mut s, "SELECT n FROM stocks").unwrap(), [vec![ScalarValue::integer(7)]]);
    }
    query(&mut s, "UPDATE batches SET n=6 WHERE k=2").unwrap();
    query(&mut s, merge).unwrap();
    assert_eq!(query(&mut s, "SELECT n FROM stocks ORDER BY k").unwrap(),
        [vec![ScalarValue::integer(8)], vec![ScalarValue::integer(6)]]);
}

#[test]
fn merge_counts_unchanged_matches_and_rejects_duplicate_updates() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE TABLE dst(k int UNIQUE, v int)",
        "CREATE TABLE src(k int, v int)",
        "INSERT INTO dst VALUES (1,9)",
        "INSERT INTO src VALUES (1,9)",
    ] {
        query(&mut s, sql).unwrap();
    }
    let merge = "MERGE INTO dst t USING src s ON t.k=s.k WHEN MATCHED THEN UPDATE SET v=s.v";
    let reply = s.query(merge.as_bytes(), None, false, |_, _, _| Ok(())).unwrap();
    assert!(matches!(reply, super::Reply::Command("MERGE", Some(1))));
    query(&mut s, "INSERT INTO src VALUES (1,11)").unwrap();
    let err = query(&mut s, merge).unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::CARDINALITY_VIOLATION);
    assert_eq!(query(&mut s, "SELECT v FROM dst").unwrap(), [vec![ScalarValue::integer(9)]]);
}

#[test]
fn sql_function_defers_trigger_to_the_callers_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE TABLE queue(n int)",
        "CREATE TABLE events(n int)",
        "CREATE FUNCTION record_event() RETURNS trigger LANGUAGE plpgsql AS \
         $$BEGIN INSERT INTO events VALUES (NEW.n); RETURN NULL; END$$",
        "CREATE CONSTRAINT TRIGGER log_insert AFTER INSERT ON queue INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION record_event()",
        "CREATE FUNCTION enqueue() RETURNS void LANGUAGE sql AS 'INSERT INTO queue VALUES (41)'",
        "BEGIN",
        "SELECT enqueue()",
    ] {
        query(&mut s, sql).unwrap();
    }
    assert!(query(&mut s, "SELECT n FROM events").unwrap().is_empty());
    query(&mut s, "COMMIT").unwrap();
    query(&mut s, "SELECT enqueue()").unwrap();
    assert_eq!(query(&mut s, "SELECT n FROM events").unwrap(), vec![vec![ScalarValue::integer(41)]; 2]);
}

#[test]
fn large_object_reads_use_the_function_owner_only_during_a_definer_call() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE ROLE reader",
        "SELECT lo_create(2301)",
        "SELECT lo_put(2301, 0, 'abc')",
        "CREATE FUNCTION read_obj() RETURNS bytea LANGUAGE sql SECURITY DEFINER AS 'SELECT lo_get(2301)'",
        "GRANT EXECUTE ON FUNCTION read_obj() TO reader",
        "SET ROLE reader",
    ] {
        query(&mut s, sql).unwrap();
    }
    let rows = query(&mut s, "SELECT read_obj()").unwrap();
    assert_eq!(rows[0][0].as_bytes().unwrap().unwrap(), b"abc");
    let err = query(&mut s, "SELECT lo_get(2301)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn locking_select_reserves_hidden_keys_until_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut reader = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut writer = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE TABLE items(id int)", "INSERT INTO items VALUES(1),(1)", "BEGIN"] {
        query(&mut reader, sql).unwrap();
    }
    assert_eq!(query(&mut reader, "SELECT * FROM items FOR UPDATE").unwrap().len(), 2);
    query(&mut writer, "SET lock_timeout='100ms'").unwrap();
    let err = query(&mut writer, "UPDATE items SET id=2").unwrap_err();
    assert!(matches!(engine::transaction_failure(&err), Some(TxFailure::Conflict)), "{err:?}");
    query(&mut reader, "ROLLBACK").unwrap();
    query(&mut writer, "UPDATE items SET id=2").unwrap();
    assert_eq!(query(&mut reader, "SELECT * FROM items WHERE id=2").unwrap().len(), 2);
}

#[test]
fn large_object_pages_and_grants_survive_restart_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    {
        let instance = Instance::open(dir.path()).unwrap();
        let mut s = Session::new(instance.main, config.clone(), || false, 1);
        for sql in ["CREATE ROLE producer", "CREATE ROLE consumer", "SET ROLE producer",
            "SELECT lo_create(2100)", "SELECT lo_put(2100,2047,'abc')",
            "GRANT SELECT ON LARGE OBJECT 2100 TO consumer", "BEGIN",
            "SELECT lo_unlink(2100)", "ROLLBACK"] {
            query(&mut s, sql).unwrap();
        }
    }
    let instance = Instance::open_existing(dir.path()).unwrap();
    let mut s = Session::new(instance.main, config, || false, 2);
    assert_eq!(query(&mut s, "SELECT pageno FROM pg_largeobject WHERE loid=2100 ORDER BY pageno")
        .unwrap().len(), 2);
    query(&mut s, "SET ROLE consumer").unwrap();
    let data = query(&mut s, "SELECT lo_get(2100,2046,4)").unwrap();
    assert_eq!(data[0][0].as_bytes().unwrap().unwrap(), b"\0abc");
    let err = query(&mut s, "SELECT lo_unlink(2100)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
    query(&mut s, "RESET ROLE").unwrap();
    query(&mut s, "DROP OWNED BY producer").unwrap();
    assert!(query(&mut s, "SELECT loid FROM pg_largeobject").unwrap().is_empty());
    query(&mut s, "DROP ROLE producer, consumer").unwrap();
}

#[test]
fn createdb_pins_the_owner_until_the_dependency_commits() {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let engine = instance.main.engine().clone();
    let mut admin = Session::new(instance.main.clone(), config.clone(), || false, 1);
    query(&mut admin, "CREATE ROLE builder CREATEDB").unwrap();
    query(&mut admin, "CREATE ROLE unrelated").unwrap();
    query(&mut admin, "SET lock_timeout='100ms'").unwrap();
    let owner = database(&engine).resolver(&engine.snapshot(None).unwrap()).role_id("builder").unwrap();
    // SQL disallows CREATE DATABASE in a transaction block. Hold its DDL
    // transaction open here to test the interval before the commit.
    // blocking_clients omits internal transactions (client 0).
    const CREATOR: u32 = 3;
    let tx = engine.begin_client_transaction(
        engine::Isolation::ReadCommitted, false, Some(Instant::now() + Duration::from_secs(10)), CREATOR, false,
    ).unwrap();
    let ddl = ::ddl::Ddl::in_transaction(
        database(&engine), engine.catalog_transaction(&tx), owner, catalog::SearchPath::new(&[], ""),
    );
    ::ddl::test_support::create_database(&ddl, "building").unwrap();
    query(&mut admin, "DROP ROLE unrelated").unwrap();
    let err = query(&mut admin, "DROP ROLE builder").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::LOCK_NOT_AVAILABLE);

    // The waiting statement must see the dependency committed after its
    // initial lookup.
    let waiter = std::thread::spawn(move || {
        let mut dropper = Session::new(instance.main, config, || false, 2);
        query(&mut dropper, "SET lock_timeout='10s'").unwrap();
        let err = query(&mut dropper, "DROP ROLE builder").unwrap_err();
        crate::into_diagnostic(err).unwrap().state
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !engine.blocking_clients(2).contains(&CREATOR) {
        assert!(Instant::now() < deadline, "DROP ROLE did not wait for CREATE DATABASE");
        std::thread::sleep(Duration::from_millis(5));
    }
    engine.commit(&tx).unwrap();
    assert_eq!(waiter.join().unwrap(), sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
}

fn with_role_waiter(
    before: &[&str], waiting: &[&'static str], during: &[&str], expected: Option<sql_error::SqlState>,
    check: impl FnOnce(&mut Session),
) {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let engine = instance.main.engine().clone();
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    for sql in ["SET lock_timeout='5s'", "CREATE ROLE donor", "CREATE ROLE recipient",
        "CREATE ROLE spare", "CREATE TABLE moved(i int)", "ALTER TABLE moved OWNER TO donor",
        "GRANT CREATE ON DATABASE test TO donor", "BEGIN"]
        .into_iter().chain(before.iter().copied())
    {
        query(&mut holder, sql).unwrap();
    }
    let statements = waiting.to_vec();
    let waiter = std::thread::spawn(move || {
        let mut session = Session::new(instance.main, config, || false, 2);
        query(&mut session, "SET lock_timeout='10s'").unwrap();
        let (statement, setup) = statements.split_last().unwrap();
        for sql in setup {
            query(&mut session, sql).unwrap();
        }
        let state = query(&mut session, statement).err().map(|err| crate::into_diagnostic(err).unwrap().state);
        if !setup.is_empty() {
            query(&mut session, "ROLLBACK").unwrap();
        }
        state
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !engine.blocking_clients(2).contains(&1) {
        assert!(Instant::now() < deadline, "{waiting:?} did not block");
        std::thread::sleep(Duration::from_millis(5));
    }
    for sql in during {
        query(&mut holder, sql).unwrap();
    }
    query(&mut holder, "COMMIT").unwrap();
    assert_eq!(waiter.join().unwrap(), expected);
    check(&mut holder);
}

fn assert_moved_owner(session: &mut Session, owner: &str) {
    let roles = query(session, &format!("SELECT oid FROM pg_roles WHERE rolname='{owner}'")).unwrap();
    assert_eq!(roles.len(), 1);
    assert_eq!(query(session, "SELECT relowner FROM pg_class WHERE relname='moved'").unwrap(), roles);
}

#[test]
fn role_drop_never_waits_with_the_other_cleanup_lock_held() {
    let transfer = "REASSIGN OWNED BY donor TO recipient";
    let unrelated = "CREATE TABLE unrelated(i int)";
    for (first, next) in [(transfer, unrelated), (unrelated, transfer)] {
        with_role_waiter(&[first], &["DROP ROLE recipient"], &[next],
            Some(sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST), |s| assert_moved_owner(s, "recipient"));
    }
}

#[test]
fn reassign_keeps_the_original_source_oids_after_waiting() {
    with_role_waiter(
        &["LOCK TABLE moved IN ACCESS EXCLUSIVE MODE"],
        &["REASSIGN OWNED BY donor, spare TO recipient"],
        &["DROP ROLE spare", "CREATE ROLE spare", "CREATE TABLE later(i int)", "ALTER TABLE later OWNER TO spare"],
        None,
        |session| {
            assert_moved_owner(session, "recipient");
            assert_eq!(query(session, "SELECT relowner FROM pg_class WHERE relname='later'").unwrap(),
                query(session, "SELECT oid FROM pg_roles WHERE rolname='spare'").unwrap());
        },
    );
}

#[test]
fn ownership_waiters_leave_unrelated_ddl_unblocked() {
    for (statement, owner) in [
        ("DROP OWNED BY donor", "recipient"),
        ("ALTER TABLE moved OWNER TO spare", "spare"),
    ] {
        with_role_waiter(
            &["REASSIGN OWNED BY donor TO recipient"],
            &[statement],
            &["CREATE TABLE unrelated(i int)"],
            None,
            |s| assert_moved_owner(s, owner),
        );
    }
}

#[test]
fn drop_owned_rechecks_the_selected_dependency_even_if_the_owner_returns() {
    with_role_waiter(
        &["REASSIGN OWNED BY donor TO recipient"],
        &["DROP OWNED BY donor"],
        &["REASSIGN OWNED BY recipient TO donor"],
        None,
        |s| assert_moved_owner(s, "donor"),
    );
}

#[test]
fn membership_waiters_leave_unrelated_ddl_unblocked() {
    for statement in [
        "REVOKE recipient FROM spare GRANTED BY donor",
        "GRANT recipient TO spare WITH SET FALSE GRANTED BY donor",
        "DROP ROLE spare",
    ] {
        with_role_waiter(
            &["GRANT recipient TO donor WITH ADMIN OPTION", "GRANT recipient TO spare GRANTED BY donor",
              "COMMIT", "BEGIN", "DROP OWNED BY donor"],
            &[statement],
            &["CREATE TABLE unrelated(i int)"],
            Some(sql_error::SqlState::INTERNAL_ERROR),
            |s| {
                assert_eq!(query(s, "SELECT pg_has_role('spare','recipient','MEMBER')").unwrap(),
                    query(s, "SELECT false").unwrap());
                // Also checks that the shared grantor dependency was removed.
                query(s, "DROP ROLE donor").unwrap();
            },
        );
    }
}

#[test]
fn membership_row_waiters_do_not_pin_the_member_or_grantor() {
    for statement in [
        "REVOKE recipient FROM spare GRANTED BY donor",
        "GRANT recipient TO spare WITH SET FALSE GRANTED BY donor",
        "GRANT recipient TO spare, fresh WITH SET FALSE GRANTED BY donor",
    ] {
        for dropped in ["spare", "donor"] {
            with_role_waiter(
                &["CREATE ROLE fresh", "GRANT recipient TO donor WITH ADMIN OPTION",
                  "GRANT recipient TO spare GRANTED BY donor", "COMMIT", "BEGIN", "DROP OWNED BY donor"],
                &[statement],
                &[&format!("DROP ROLE {dropped}")],
                Some(sql_error::SqlState::INTERNAL_ERROR),
                |s| {
                    assert!(query(s, &format!("SELECT oid FROM pg_roles WHERE rolname='{dropped}'")).unwrap().is_empty());
                    assert_eq!(query(s, "SELECT pg_has_role('fresh','recipient','MEMBER')").unwrap(),
                        query(s, "SELECT false").unwrap());
                },
            );
        }
    }
}

#[test]
fn earlier_membership_statement_does_not_block_unrelated_ddl() {
    for prior in [
        "GRANT x TO z",
        "GRANT x TO y",
        "GRANT x TO y WITH SET FALSE",
        "REVOKE x FROM y",
        "REVOKE x FROM z",
    ] {
        with_role_waiter(
            &["CREATE ROLE x", "CREATE ROLE y", "CREATE ROLE z", "GRANT x TO y",
              "GRANT recipient TO donor WITH ADMIN OPTION", "GRANT recipient TO spare GRANTED BY donor",
              "COMMIT", "BEGIN", "DROP OWNED BY donor"],
            &["BEGIN", prior, "REVOKE recipient FROM spare GRANTED BY donor"],
            &["CREATE TABLE unrelated(i int)"],
            Some(sql_error::SqlState::INTERNAL_ERROR),
            |s| {
                assert_eq!(query(s, "SELECT pg_has_role('y','x','SET'), pg_has_role('z','x','MEMBER')").unwrap(),
                    query(s, "SELECT true, false").unwrap());
                query(s, "DROP ROLE donor").unwrap();
            },
        );
    }
}

#[test]
fn membership_row_wait_does_not_block_a_disjoint_path() {
    for (prior, grant, expected) in [("GRANT x TO z", "GRANT x TO y", "SELECT true, false"),
                                    ("GRANT x TO y", "REVOKE x FROM y", "SELECT false, false")] {
        with_role_waiter(
            &["CREATE ROLE x", "CREATE ROLE y", "CREATE ROLE z", "CREATE ROLE u", "CREATE ROLE v", prior,
              "GRANT recipient TO donor WITH ADMIN OPTION", "GRANT recipient TO spare GRANTED BY donor",
              "COMMIT", "BEGIN", "DROP OWNED BY donor"],
            &["BEGIN", "GRANT u TO v", "REVOKE recipient FROM spare GRANTED BY donor"],
            &[grant],
            Some(sql_error::SqlState::INTERNAL_ERROR),
            |s| {
                assert_eq!(query(s, "SELECT pg_has_role('y','x','MEMBER'), pg_has_role('v','u','MEMBER')").unwrap(),
                    query(s, expected).unwrap());
                query(s, "DROP ROLE donor").unwrap();
            },
        );
    }
}

fn with_disjoint_roles(test: impl FnOnce(&mut Session, &mut Session)) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut a = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut b = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE x", "CREATE ROLE y", "CREATE ROLE z",
                "CREATE ROLE recipient", "CREATE ROLE donor", "CREATE ROLE spare"] {
        query(&mut a, sql).unwrap();
    }
    for s in [&mut a, &mut b] {
        query(s, "SET lock_timeout='2s'").unwrap();
    }
    test(&mut a, &mut b);
}

#[test]
fn membership_revoke_then_grant_avoids_lock_upgrade() {
    // Disjoint transactions must now make progress before either commits.
    with_disjoint_roles(|a, b| {
        query(a, "GRANT x TO y").unwrap();
        query(b, "GRANT recipient TO spare").unwrap();
        query(a, "BEGIN").unwrap();
        query(b, "BEGIN").unwrap();
        query(a, "REVOKE x FROM y").unwrap();
        query(b, "REVOKE recipient FROM spare").unwrap();
        query(a, "GRANT x TO z").unwrap();
        query(b, "GRANT recipient TO donor").unwrap();
        query(a, "COMMIT").unwrap();
        query(b, "ROLLBACK").unwrap();
        assert_eq!(query(a, "SELECT pg_has_role('y','x','MEMBER'), pg_has_role('z','x','MEMBER')").unwrap(),
            query(a, "SELECT false, true").unwrap());
        assert_eq!(query(a, "SELECT pg_has_role('spare','recipient','MEMBER'), pg_has_role('donor','recipient','MEMBER')").unwrap(),
            query(a, "SELECT true, false").unwrap());
    });
}

#[test]
fn membership_and_settings_can_be_changed_in_either_order() {
    for (first, second) in [
        ("CREATE ROLE local_holder", "CREATE TABLE unrelated(i int)"),
        ("CREATE TABLE local_hold(i int)", "CREATE ROLE unrelated"),
    ] {
        with_disjoint_roles(|a, b| {
            query(a, "BEGIN").unwrap();
            query(a, "GRANT x TO y").unwrap();
            query(b, "BEGIN").unwrap();
            query(b, first).unwrap();
            query(b, "GRANT recipient TO spare").unwrap();
            query(a, second).unwrap();
            query(a, "COMMIT").unwrap();
            query(b, "COMMIT").unwrap();
            assert_eq!(query(a, "SELECT pg_has_role('y','x','MEMBER'), pg_has_role('spare','recipient','MEMBER')").unwrap(),
                query(a, "SELECT true, true").unwrap());
        });
    }
}

#[test]
fn membership_creation_checks_creator_and_name_before_parents() {
    with_disjoint_roles(|a, b| {
        query(a, "BEGIN").unwrap();
        query(a, "GRANT x TO y").unwrap();
        let err = query(b, "CREATE ROLE z IN ROLE missing").unwrap_err();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DUPLICATE_OBJECT);
        query(b, "SET ROLE spare").unwrap();
        for sql in ["CREATE ROLE child IN ROLE missing", "CREATE ROLE child IN ROLE x"] {
            let err = query(b, sql).unwrap_err();
            assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
        }
        query(a, "ROLLBACK").unwrap();
    });
}

#[test]
fn membership_creation_does_not_upgrade_a_settings_pin_on_drop() {
    for (left, right) in [
        ("CREATE ROLE a", "CREATE ROLE b"),
        ("CREATE ROLE a IN ROLE x", "CREATE ROLE b IN ROLE recipient"),
    ] {
        with_disjoint_roles(|a, b| {
            query(a, "BEGIN").unwrap();
            query(a, left).unwrap();
            query(b, "BEGIN").unwrap();
            query(b, right).unwrap();
            query(a, "DROP ROLE a").unwrap();
            query(a, "COMMIT").unwrap();
            query(b, "DROP ROLE b").unwrap();
            query(b, "COMMIT").unwrap();
            assert!(query(b, "SELECT oid FROM pg_roles WHERE rolname IN ('a','b')").unwrap().is_empty());
        });
    }
}

#[test]
fn membership_paths_protect_a_cycle_with_four_distinct_endpoints() {
    for commit in [true, false] {
        with_role_waiter(
            &["CREATE ROLE fourth", "GRANT recipient TO donor", "GRANT fourth TO spare",
              "COMMIT", "BEGIN", "GRANT spare TO recipient"],
            &["GRANT donor TO fourth"],
            if commit { &[] } else { &["ROLLBACK", "BEGIN"] },
            commit.then_some(sql_error::SqlState::INVALID_GRANT_OPERATION),
            |s| {
                let expected = if commit { "SELECT true, false" } else { "SELECT false, true" };
                assert_eq!(query(s, "SELECT pg_has_role('donor','fourth','MEMBER'), pg_has_role('fourth','donor','MEMBER')").unwrap(),
                    query(s, expected).unwrap());
            },
        );
    }
}

#[test]
fn initial_members_cannot_bridge_a_concurrent_grant_into_a_cycle() {
    with_role_waiter(
        &["GRANT donor TO recipient"],
        &["CREATE ROLE bridge IN ROLE recipient ROLE donor"],
        &["CREATE TABLE unrelated(i int)"],
        Some(sql_error::SqlState::INVALID_GRANT_OPERATION),
        |s| assert!(query(s, "SELECT oid FROM pg_roles WHERE rolname='bridge'").unwrap().is_empty()),
    );
}

#[test]
fn mixed_membership_batch_rolls_back_options_and_new_dependencies() {
    with_role_waiter(
        &["CREATE ROLE fresh", "CREATE ROLE bad", "GRANT recipient TO donor WITH ADMIN OPTION",
          "GRANT recipient TO spare GRANTED BY donor", "COMMIT", "BEGIN", "GRANT bad TO recipient"],
        &["GRANT recipient TO spare, fresh, bad WITH SET FALSE GRANTED BY donor"],
        &[],
        Some(sql_error::SqlState::INVALID_GRANT_OPERATION),
        |s| {
            assert_eq!(query(s, "SELECT pg_has_role('spare','recipient','SET'), pg_has_role('fresh','recipient','MEMBER')").unwrap(),
                query(s, "SELECT true, false").unwrap());
            query(s, "REVOKE recipient FROM spare GRANTED BY donor").unwrap();
            query(s, "DROP OWNED BY donor").unwrap();
            query(s, "DROP ROLE donor").unwrap();
        },
    );
}

#[test]
fn concurrent_opposite_grants_cannot_close_a_cycle() {
    with_role_waiter(
        &["GRANT donor TO recipient"],
        &["GRANT recipient TO donor"],
        &[],
        Some(sql_error::SqlState::INVALID_GRANT_OPERATION),
        |s| {
            assert_eq!(query(s, "SELECT pg_has_role('recipient','donor','MEMBER'), pg_has_role('donor','recipient','MEMBER')").unwrap(),
                query(s, "SELECT true, false").unwrap());
        },
    );
}

#[test]
fn failed_membership_batch_preserves_earlier_member_and_dependency() {
    with_role_waiter(
        &["CREATE ROLE first_member", "CREATE ROLE other_grantor",
          "GRANT recipient TO donor, other_grantor WITH ADMIN OPTION",
          "GRANT recipient TO first_member GRANTED BY other_grantor",
          "GRANT recipient TO spare GRANTED BY donor",
          "COMMIT", "BEGIN", "DROP OWNED BY donor"],
        &["DROP ROLE first_member, spare"],
        &["CREATE TABLE unrelated(i int)"],
        Some(sql_error::SqlState::INTERNAL_ERROR),
        |s| {
            assert_eq!(query(s, "SELECT pg_has_role('first_member','recipient','MEMBER')").unwrap(),
                query(s, "SELECT true").unwrap());
            let err = query(s, "DROP ROLE other_grantor").unwrap_err();
            assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
            query(s, "DROP ROLE first_member, other_grantor, spare, donor").unwrap();
        },
    );
}

#[test]
fn membership_waiter_can_update_the_original_row_after_rollback() {
    with_role_waiter(
        &["GRANT recipient TO donor WITH ADMIN OPTION", "GRANT recipient TO spare GRANTED BY donor",
          "COMMIT", "BEGIN", "DROP OWNED BY donor"],
        &["GRANT recipient TO spare WITH SET FALSE GRANTED BY donor"],
        &["CREATE TABLE unrelated(i int)", "ROLLBACK", "BEGIN"],
        None,
        |s| {
            assert_eq!(query(s, "SELECT pg_has_role('spare','recipient','MEMBER'), pg_has_role('spare','recipient','SET')").unwrap(),
                query(s, "SELECT true, false").unwrap());
            assert_moved_owner(s, "donor");
        },
    );
}

#[test]
fn drop_owned_does_not_rebind_sources_or_expand_the_current_scan() {
    for alter in ["ALTER TABLE moved RENAME TO renamed", "ALTER TABLE moved ADD COLUMN j int"] {
        with_role_waiter(
            &["LOCK TABLE moved IN ACCESS EXCLUSIVE MODE"],
            &["DROP OWNED BY donor, spare"],
            &[alter, "DROP ROLE spare", "CREATE ROLE spare",
              "CREATE TABLE kept(i int)", "ALTER TABLE kept OWNER TO spare",
              "CREATE TABLE later(i int)", "ALTER TABLE later OWNER TO donor"],
            None,
            |s| {
                assert!(query(s, "SELECT oid FROM pg_class WHERE relname IN ('moved','renamed')").unwrap().is_empty());
                for (table, role) in [("kept", "spare"), ("later", "donor")] {
                    assert_eq!(query(s, &format!("SELECT relowner FROM pg_class WHERE relname='{table}'")).unwrap(),
                        query(s, &format!("SELECT oid FROM pg_roles WHERE rolname='{role}'")).unwrap());
                }
            },
        );
    }
}

#[test]
fn drop_owned_scans_the_next_role_only_after_waiting() {
    with_role_waiter(
        &["LOCK TABLE moved IN ACCESS EXCLUSIVE MODE"],
        &["DROP OWNED BY donor, recipient"],
        &["ALTER TABLE moved OWNER TO recipient", "CREATE TABLE later(i int)",
          "ALTER TABLE later OWNER TO recipient", "GRANT CREATE ON DATABASE test TO recipient"],
        None,
        |s| {
            assert!(query(s, "SELECT oid FROM pg_class WHERE relname IN ('moved','later')").unwrap().is_empty());
            query(s, "DROP ROLE donor, recipient").unwrap();
        },
    );
}

#[test]
fn drop_role_rejects_dependencies_before_waiting_for_alter() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut dropper = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE donor", "CREATE TABLE held(i int)", "ALTER TABLE held OWNER TO donor",
                "BEGIN", "ALTER ROLE donor LOGIN"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut dropper, "SET lock_timeout='1s'").unwrap();
    let err = query(&mut dropper, "DROP ROLE donor").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    query(&mut holder, "GRANT CREATE ON DATABASE test TO donor").unwrap();
    query(&mut holder, "COMMIT").unwrap();
}

#[test]
fn acl_waiter_does_not_block_unrelated_object_creation() {
    for (grant, waiting) in [
        ("GRANT CREATE ON SCHEMA public TO donor", "GRANT CREATE ON SCHEMA public TO recipient"),
        ("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO donor",
         "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO recipient"),
    ] {
        with_role_waiter(
            &[grant, "COMMIT", "BEGIN", "DROP OWNED BY donor"],
            &[waiting],
            &["CREATE TABLE unrelated(i int)"],
            Some(sql_error::SqlState::INTERNAL_ERROR),
            |s| { query(s, "DROP ROLE donor, recipient").unwrap(); },
        );
    }
}

#[test]
fn drop_owned_does_not_overwrite_a_concurrent_database_grant() {
    with_role_waiter(
        &["GRANT CREATE ON DATABASE test TO recipient"],
        &["DROP OWNED BY donor"],
        &["CREATE TABLE unrelated(i int)"],
        Some(sql_error::SqlState::INTERNAL_ERROR),
        |s| {
            for role in ["donor", "recipient"] {
                let sql = format!("SELECT has_database_privilege('{role}','test','CREATE')");
                assert_eq!(query(s, &sql).unwrap(), query(s, "SELECT true").unwrap());
            }
        },
    );
}

#[test]
fn alter_role_does_not_hold_the_settings_lock_while_dropping_another_role() {
    for statement in ["REASSIGN OWNED BY donor TO recipient", "GRANT CREATE ON DATABASE test TO recipient"] {
        with_role_waiter(
            &[statement],
            &["BEGIN", "ALTER ROLE spare LOGIN", "DROP ROLE recipient"],
            &["CREATE TABLE unrelated(i int)"],
            Some(sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST),
            |s| {
                assert_eq!(query(s, "SELECT rolcanlogin FROM pg_roles WHERE rolname='spare'").unwrap(),
                    query(s, "SELECT false").unwrap());
            },
        );
    }
}

#[test]
fn reassign_database_requires_createdb_before_transferring_local_objects() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql);
    run("CREATE ROLE donor CREATEDB").unwrap();
    run("CREATE ROLE recipient").unwrap();
    run("GRANT recipient TO donor WITH SET TRUE").unwrap();
    run("GRANT CREATE ON SCHEMA public TO donor").unwrap();
    run("SET ROLE donor").unwrap();
    run("CREATE TABLE donor_table(i int)").unwrap();
    run("CREATE DATABASE donor_db").unwrap();
    run("RESET ROLE").unwrap();
    run("ALTER ROLE donor NOCREATEDB").unwrap();
    run("SET ROLE donor").unwrap();
    let err = run("REASSIGN OWNED BY donor TO recipient").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
    let table = run("SELECT relowner FROM pg_class WHERE relname='donor_table'").unwrap();
    let db = run("SELECT datdba FROM pg_database WHERE datname='donor_db'").unwrap();
    assert_eq!(table, run("SELECT oid FROM pg_roles WHERE rolname='donor'").unwrap());
    assert_eq!(db, table);
    // Without a shared database to transfer, CREATEDB is not required.
    run("DROP DATABASE donor_db").unwrap();
    run("REASSIGN OWNED BY donor TO recipient").unwrap();
    assert_eq!(run("SELECT relowner FROM pg_class WHERE relname='donor_table'").unwrap(),
        run("SELECT oid FROM pg_roles WHERE rolname='recipient'").unwrap());
}

#[test]
fn reassign_rolls_back_database_transfer_when_a_local_lock_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE donor CREATEDB", "CREATE ROLE dest", "CREATE ROLE table_owner",
        "SET ROLE donor", "CREATE DATABASE moving_db", "RESET ROLE",
        "CREATE TABLE moving(i int)", "ALTER TABLE moving OWNER TO table_owner", "BEGIN",
        "LOCK TABLE moving IN ACCESS EXCLUSIVE MODE"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut waiter, "BEGIN").unwrap();
    query(&mut waiter, "SAVEPOINT pre").unwrap();
    query(&mut waiter, "SET LOCAL lock_timeout='100ms'").unwrap();
    let err = query(&mut waiter, "REASSIGN OWNED BY donor, table_owner TO dest").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::LOCK_NOT_AVAILABLE);
    query(&mut waiter, "ROLLBACK TO pre").unwrap();
    query(&mut waiter, "COMMIT").unwrap();
    query(&mut holder, "COMMIT").unwrap();
    let donor = query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='donor'").unwrap();
    assert_eq!(query(&mut holder, "SELECT datdba FROM pg_database WHERE datname='moving_db'").unwrap(), donor);
    let original = query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='table_owner'").unwrap();
    assert_eq!(query(&mut holder, "SELECT relowner FROM pg_class WHERE relname='moving'").unwrap(), original);
    query(&mut holder, "DROP ROLE dest").unwrap();
}

#[test]
fn failed_statement_does_not_publish_partial_writes() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql);
    run("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
    run("INSERT INTO t VALUES (1)").unwrap();
    let error = crate::into_diagnostic(run("INSERT INTO t VALUES (2), (1)").unwrap_err()).unwrap();
    assert_eq!(error.state, sql_error::SqlState::UNIQUE_VIOLATION);
    assert_eq!(error.detail.as_deref(), Some("Key (id)=(1) already exists."));
    run("BEGIN").unwrap();
    run("INSERT INTO t VALUES (2)").unwrap();
    run("ROLLBACK").unwrap();
    assert_eq!(
        run("SELECT id FROM t").unwrap(),
        [vec![ScalarValue::bigint(1)]]
    );
}

#[test]
fn index_snapshot_survives_main_wal_recycling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    // Keep the payload incompressible so the writes span a WAL segment.
    let mut state = 1u64;
    let payload = ScalarValue::binary((0..131_072).flat_map(|_| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        state.to_le_bytes()
    }).collect::<Vec<_>>().into());
    {
        let db = Instance::open(dir.path()).unwrap();
        let mut writer = Session::new(db.main.clone(), config.clone(), || false, 1);
        let mut old = Session::new(db.main.clone(), config.clone(), || false, 2);
        let mut write = |sql| query(&mut writer, sql).unwrap();
        let mut read = |sql| query(&mut old, sql);
        write("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)");
        write("INSERT INTO events VALUES (1, 10)");
        write("CREATE UNIQUE INDEX by_amount ON events(amount)");
        write("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data BYTEA)");
        read("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();
        read("START TRANSACTION").unwrap();
        assert_eq!(
            read("SELECT amount FROM events WHERE id=1").unwrap(),
            [vec![ScalarValue::bigint(10)]]
        );
        write("UPDATE events SET amount=11 WHERE id=1");

        // Only progress on the main WAL proves the reader outlived its redo.
        let insert = b"INSERT INTO payloads VALUES ($1, $2)";
        let prepared = writer.describe_prepared(insert, &[]).unwrap().unwrap();
        for id in 1..=20 {
            let values = [ScalarValue::bigint(id), payload.clone()];
            writer
                .query(insert, Some((&prepared, &values)), false, |_, _, _| Ok(()))
                .unwrap();
        }
        assert!(
            db.main.engine().checkpoint().unwrap() > 0,
            "main WAL did not recycle"
        );
        let lookup = "SELECT id FROM events WHERE amount=10";
        assert_eq!(read(lookup).unwrap(), [vec![ScalarValue::bigint(1)]]);
        assert!(matches!(
            read("UPDATE events SET amount=100 WHERE id=1"),
            Err(error) if engine::transaction_failure(&error) == Some(TxFailure::StaleWrite)
        ));
        read("ROLLBACK").unwrap();
        assert!(read(lookup).unwrap().is_empty());
    }
    let db = Instance::open_existing(dir.path()).unwrap();
    let mut reader = Session::new(db.main, config, || false, 3);
    assert_eq!(
        query(&mut reader, "SELECT id FROM events WHERE amount=11").unwrap(),
        [vec![ScalarValue::bigint(1)]]
    );
    let rows = query(&mut reader, "SELECT data FROM payloads WHERE id=20").unwrap();
    assert_eq!(rows, [vec![payload]]);
}

#[test]
fn implicit_reads_pin_all_relations_without_consuming_transaction_ids() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let engine = instance.main.engine().clone();
    let mut reader = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut other = Session::new(instance.main, config, || false, 2);
    for name in ["alice", "bob"] {
        query(&mut reader, &format!("CREATE TABLE {name}(id BIGINT PRIMARY KEY)")).unwrap();
        query(&mut reader, &format!("INSERT INTO {name} VALUES(42)")).unwrap();
    }
    let before = engine.allocate_object_id().unwrap();
    for _ in 0..3 {
        assert_eq!(query(&mut reader, "SELECT id FROM alice WHERE id=42").unwrap(),
            [vec![ScalarValue::bigint(42)]]);
    }
    assert_eq!(engine.allocate_object_id().unwrap().get(), before.get() + 1);
    query(&mut other, "SET lock_timeout='20ms'").unwrap();
    let mut emitted = false;
    reader.query(b"SELECT a.id FROM alice a JOIN bob b ON b.id=a.id", None, false, |_, batch, _| {
        if !batch.is_empty() {
            assert_eq!(batch, [vec![ScalarValue::bigint(42)]]);
            for name in ["alice", "bob"] {
                assert!(matches!(query(&mut other, &format!("DROP TABLE {name}")),
                    Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))));
            }
            emitted = true;
        }
        Ok(())
    }).unwrap();
    assert!(emitted);
    query(&mut other, "DROP TABLE alice, bob").unwrap();
}

#[test]
fn hidden_rowid_keeps_all_signed_bits_across_updates_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let expected = [vec![ScalarValue::bigint(i64::MAX)]];
    {
        let instance = Instance::open(dir.path()).unwrap();
        instance.main.engine().bind(database(instance.main.engine()).database_oid().0).advance_hidden_row_ids(i64::MAX as u64 - 1, None).unwrap();
        let mut session = Session::new(instance.main, config.clone(), || false, 1);
        let mut run = |sql: &str| query(&mut session, sql).unwrap();
        run("CREATE TABLE events(v bigint UNIQUE)");
        assert_eq!(run("INSERT INTO events VALUES (1) RETURNING _rowid"), expected);
        // The allocator is exhausted. A new MVCC version needs no new key.
        assert_eq!(run("UPDATE events SET v=2 WHERE _rowid=9223372036854775807 RETURNING _rowid"), expected);
        assert_eq!(run("SELECT _rowid FROM events WHERE v=2"), expected);
    }
    let instance = Instance::open_existing(dir.path()).unwrap();
    let mut session = Session::new(instance.main, config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql).unwrap();
    assert_eq!(run("SELECT _rowid FROM events WHERE _rowid>9223372036854775806"), expected);
    assert!(run("SELECT _rowid FROM events WHERE _rowid>9223372036854775807").is_empty());
    assert_eq!(run("DELETE FROM events WHERE v=2 RETURNING _rowid"), expected);
}

#[test]
fn catalog_probes_use_declared_indexes_and_keep_residual_filters() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    query(&mut session, "CREATE SCHEMA alpha").unwrap();
    query(&mut session, "CREATE TABLE alpha.people(id BIGINT)").unwrap();
    for value in ["-1", "0", "4294967295"] {
        let sql = format!("SELECT indrelid FROM pg_index WHERE indrelid={value}");
        assert!(query(&mut session, &sql).unwrap().is_empty());
    }
    let overflow = query(&mut session, "SELECT indrelid FROM pg_index WHERE indrelid=9223372036854775807");
    assert_eq!(crate::into_diagnostic(overflow.unwrap_err()).unwrap().state,
        sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    query(&mut session, "CREATE TABLE people(id BIGINT)").unwrap();
    for (sql, expected, ty) in [
        (
            "SELECT relnamespace FROM pg_class WHERE relname='people' AND relnamespace=2200",
            2200,
            Oid::OID,
        ),
        (
            "SELECT attnum FROM pg_attribute WHERE attrelid=1259 AND attname='relname'",
            2,
            Oid::INT2,
        ),
        (
            "SELECT indrelid FROM pg_index WHERE indrelid=1259 AND indexrelid>2663",
            1259,
            Oid::OID,
        ),
        (
            "SELECT oid FROM pg_proc WHERE proname='int4eq'",
            i64::from(procedure::INT4EQ),
            Oid::OID,
        ),
    ] {
        let parsed = super::parse(sql.as_bytes(), session.compile_settings()).unwrap();
        let crate::Statement::Select { query: source, .. } =
            parsed.classify().ok().unwrap() else { panic!("expected select") };
        let access = session.read_access().unwrap();
        let plan = super::compile_read(&access, source, binding::state::Parameters::Simple)
            .unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        assert_eq!(plan.explain(|_| b"index").unwrap().access, b"SECONDARY INDEX LOOKUP", "{sql}");
        assert_eq!(plan.columns()[0].descriptor.sql_type, ty.sql_type());
        assert_eq!(query(&mut session, sql).unwrap(),
            [vec![ScalarValue::bigint(expected)]]);
    }
}

#[test]
fn empty_results_retain_catalog_types_and_projection_collations() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, r#"CREATE TABLE labels (id int, label varchar(20), c varchar(20) COLLATE "C")"#).unwrap();
    let original = session.describe_prepared(b"SELECT id FROM labels", &[]).unwrap().unwrap();
    query(&mut session, "ALTER TABLE labels ALTER COLUMN id TYPE bigint").unwrap();
    assert_eq!(original.columns[0].descriptor.sql_type, Oid::INT4.sql_type());
    let mut empty_types = |sql: &[u8]| {
        let mut types = Vec::new();
        session
            .query(sql, None, false, |columns, batch, _| {
            assert!(batch.is_empty());
            types.extend(columns.iter().map(|column| column.descriptor.sql_type.clone()));
            Ok(())
        })
            .unwrap();
        types
    };
    assert_eq!(
        empty_types(b"SELECT * FROM pg_enum LIMIT 0"),
        [Oid::OID, Oid::OID, Oid::FLOAT4, Oid::NAME].map(Oid::sql_type),
    );
    let label = Oid::VARCHAR.declared(20).unwrap();
    assert_eq!(label.collation_oid(), Oid::DEFAULT_COLLATION);
    let c = label.with_collation_oid(Oid::C_COLLATION).unwrap();
    assert_eq!(
        empty_types(br#"SELECT id, label COLLATE "C", label, c FROM labels"#),
        [Oid::INT8.sql_type(), c.clone(), label, c],
    );
}

#[test]
fn only_the_selected_index_must_be_readable() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql);
    run("CREATE TABLE items(id INT PRIMARY KEY, a INT, b INT)").unwrap();
    run("CREATE INDEX items_a ON items(a)").unwrap();
    run("CREATE INDEX items_b ON items(b)").unwrap();
    run("INSERT INTO items VALUES(1,2,3)").unwrap();

    run("UPDATE items SET a=4 WHERE id=1").unwrap();
    assert_eq!(
        run("SELECT b FROM items WHERE a=4").unwrap(),
        [vec![ScalarValue::integer(3)]]
    );
    run("UPDATE items SET a=2 WHERE id=1").unwrap();

    // SQL cannot make one physical index unavailable while retaining its catalog entry.
    let engine = instance.main.engine();
    let table = database(engine)
        .find_table(&engine.snapshot(None).unwrap(), "items")
        .unwrap()
        .unwrap();
    let unavailable = table
        .indexes
        .iter()
        .find(|i| i.name == b"items_b")
        .unwrap()
        .tablet;
    let tx = engine
        .begin(engine::Isolation::ReadCommitted, false)
        .unwrap();
    engine.stage_retire_tablets(&tx, &[unavailable]).unwrap();
    engine.commit(&tx).unwrap();
    let version = engine.snapshot(None).unwrap().version();
    for _ in 0..6 {
        engine.maintain(version).unwrap();
    }
    assert!(matches!(
        engine.validate_tablet(unavailable),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));

    assert_eq!(
        run("SELECT a FROM items WHERE id=1").unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
    assert_eq!(
        run("SELECT b FROM items").unwrap(),
        [vec![ScalarValue::integer(3)]]
    );
    assert_eq!(
        run("SELECT b FROM items WHERE a=2").unwrap(),
        [vec![ScalarValue::integer(3)]]
    );
    // A stable locator keeps the unmodified b posting valid. Changing b
    // must still fail atomically, including the staged change to items_a.
    run("UPDATE items SET a=4 WHERE id=1").unwrap();
    assert_eq!(
        run("SELECT a,b FROM items WHERE a=4").unwrap(),
        [vec![ScalarValue::integer(4), ScalarValue::integer(3)]]
    );
    run("UPDATE items SET a=2 WHERE id=1").unwrap();
    let error = run("UPDATE items SET a=4,b=5 WHERE id=1").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::SERIALIZATION_FAILURE
    );
    assert_eq!(
        run("SELECT a,b FROM items WHERE a=2").unwrap(),
        [vec![ScalarValue::integer(2), ScalarValue::integer(3)]]
    );
    assert!(run("SELECT b FROM items WHERE a=4").unwrap().is_empty());
    let error = run("SELECT a FROM items WHERE b=3").unwrap_err();
    assert!(
        matches!(error.find::<engine::TabletError>(), Some(engine::TabletError::UnregisteredTablet(id)) if *id == unavailable)
    );
}

#[test]
fn point_access_requires_the_original_operator_and_procedure_pair() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE t(id bigint PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO t VALUES (1),(2)").unwrap();
    let sql = "SELECT id FROM t WHERE id=2";
    let check = |session: &mut Session, point: bool, expected: i64| {
        let parsed = super::parse(sql.as_bytes(), session.compile_settings()).unwrap();
        let crate::Statement::Select { query: source, .. } = parsed.classify().ok().unwrap()
            else { panic!("expected SELECT") };
        let access = session.read_access().unwrap();
        let plan = super::compile_read(&access, source, binding::state::Parameters::Simple)
            .unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        assert_eq!(plan.primary_point_table().is_some(), point);
        drop(access);
        assert_eq!(query(session, sql).unwrap(), [vec![ScalarValue::bigint(expected)]]);
    };
    check(&mut session, true, 2);
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    // int8 = int4 now invokes int84lt. A point probe for 2 would miss 1.
    database(engine).edit(&transaction, &snapshot)
        .replace_operator_procedure_for_test(Oid(416), procedure::INT84LT).unwrap();
    check(&mut session, false, 1);
    query(&mut session, "ROLLBACK").unwrap();
    check(&mut session, true, 2);
}

#[test]
fn comparison_procedure_controls_index_selection_and_execution() {
    use catalog::Oid;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    query(&mut session, "CREATE TABLE t (id INT PRIMARY KEY, v INT)").unwrap();
    query(&mut session, "CREATE INDEX t_v ON t(v)").unwrap();
    query(&mut session, "INSERT INTO t VALUES (1,1),(2,2),(3,3)").unwrap();
    // A warm point plan must not hide an operator change private to this transaction.
    let point = "SELECT id FROM t WHERE id=3";
    assert_eq!(query(&mut session, point).unwrap(), [vec![ScalarValue::integer(3)]]);
    assert!(session.point_reads.contains(
        crate::PointRead::recognize(point.as_bytes()).unwrap(),
        session.compile_settings(),
    ));
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let view = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let edit = database(engine).edit(&transaction, &view);
    // int4pl and int4mi have identical signatures. The catalog selects the operation.
    edit.replace_operator_procedure_for_test(Oid(551), procedure::INT4MI).unwrap();
    // Keep the operator keys unchanged. Make int4 '=' run int4lt and
    // '>=' run int4gt. An equality index probe would lose the matching rows.
    edit.replace_operator_procedure_for_test(Oid(96), procedure::INT4LT)
        .unwrap();
    edit.replace_operator_procedure_for_test(Oid(525), procedure::INT4GT)
        .unwrap();
    // Swap only int4 < int8 for int4 > int8. A binder widening both
    // operands to int8 would incorrectly keep the ordinary less-than result.
    edit.replace_operator_procedure_for_test(Oid(37), procedure::INT48GT)
        .unwrap();
    // NOT IN combines the resolved <> procedure with ALL.
    edit.replace_operator_procedure_for_test(Oid(518), procedure::INT4GT)
        .unwrap();
    let mut check = |sql: &str, expected: &[i32]| {
        let rows = query(&mut session, sql).unwrap_or_else(|_| panic!("{sql} failed"));
        assert_eq!(
            rows,
            expected
                .iter()
                .map(|&v| vec![ScalarValue::integer(v)])
                .collect::<Vec<_>>(),
            "{sql}"
        );
    };
    check("SELECT id+1 FROM t ORDER BY id", &[0, 1, 2]);
    check("SELECT id FROM t WHERE id<2147483648 ORDER BY id", &[]);
    check(point, &[1, 2]);
    check("SELECT id FROM t WHERE id=3 ORDER BY id", &[1, 2]);
    check("SELECT id FROM t WHERE v=3 ORDER BY id", &[1, 2]);
    check("SELECT id FROM t WHERE id IN (3) ORDER BY id", &[1, 2]);
    check("SELECT id FROM t WHERE id NOT IN (1,3) ORDER BY id", &[]);
    check("SELECT id FROM t WHERE id IN (2,3) ORDER BY id", &[1, 2]);
    check("SELECT id FROM t WHERE id BETWEEN 1 AND 3 ORDER BY id", &[2, 3]);
    check("SELECT id FROM t WHERE id BETWEEN v AND 3 ORDER BY id", &[]);
    check(
        "SELECT a.id FROM t a JOIN t b ON a.id=b.id ORDER BY a.id",
        &[1, 1, 2],
    );
    check("UPDATE t SET v=9 WHERE id=2", &[]);
    check("SELECT v FROM t ORDER BY id", &[9, 2, 3]);
    check("ROLLBACK", &[]);
    check(point, &[3]);
    check("SELECT id+1 FROM t ORDER BY id", &[2, 3, 4]);
    check("SELECT id FROM t WHERE id=3 ORDER BY id", &[3]);
}

#[test]
fn point_templates_follow_committed_operator_changes_and_integer_literal_types() {
    use catalog::Oid;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    query(&mut session, "CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO t VALUES (1),(2),(2147483648)").unwrap();
    let small = "SELECT id FROM t WHERE id=2";
    let large = "SELECT id FROM t WHERE id=2147483648";
    assert_eq!(query(&mut session, small).unwrap(), [vec![ScalarValue::bigint(2)]]);

    // Only int8 = int4 changes to int84lt. Both literals have the same SQL
    // shape, but int8 = int8 must keep using its own operator and procedure.
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let view = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    database(engine).edit(&transaction, &view)
        .replace_operator_procedure_for_test(Oid(416), procedure::INT84LT).unwrap();
    query(&mut session, "COMMIT").unwrap();
    assert_eq!(query(&mut session, small).unwrap(), [vec![ScalarValue::bigint(1)]]);
    assert_eq!(query(&mut session, large).unwrap(), [vec![ScalarValue::bigint(2147483648)]]);
    assert_eq!(query(&mut session, small).unwrap(), [vec![ScalarValue::bigint(1)]]);
}

#[test]
fn filtered_rows_reach_the_session_with_the_declared_projection_types() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    query(
        &mut session,
        "CREATE TABLE t(id BIGINT PRIMARY KEY,amount BIGINT,enabled BIGINT)",
    )
    .unwrap();
    query(
        &mut session,
        "INSERT INTO t VALUES(1,10,1),(2,9223372036854775807,0),(3,NULL,1),(4,30,1)",
    )
    .unwrap();

    let mut rows = Vec::new();
    let statement = b"SELECT id,amount*2 AS total,100 AS marker FROM t WHERE enabled=1";
    session
        .query(statement, None, false, |columns, batch, _| {
            let expected_types = [Oid::INT8.sql_type(), Oid::INT8.sql_type(), Oid::INT4.sql_type()];
            assert_eq!(columns.len(), expected_types.len());
            for (column, declaration) in columns.iter().zip(&expected_types) {
                assert_eq!(&column.descriptor.sql_type, declaration);
            }
            for row in &batch {
                assert_eq!(row.len(), expected_types.len());
                for (value, declaration) in row.iter().zip(&expected_types) {
                    value.validate_type(declaration).unwrap();
                }
            }
            rows.extend(batch);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        rows,
        [
            vec![
                ScalarValue::bigint(1),
                ScalarValue::bigint(20),
                ScalarValue::integer(100)
            ],
            vec![
                ScalarValue::bigint(3),
                ScalarValue::NULL,
                ScalarValue::integer(100)
            ],
            vec![
                ScalarValue::bigint(4),
                ScalarValue::bigint(60),
                ScalarValue::integer(100)
            ],
        ]
    );
    let mut calls = 0;
    session
        .query(
            b"SELECT id,amount FROM t WHERE enabled=9",
            None,
            false,
            |columns, batch, _| {
                assert_eq!(columns.len(), 2);
                assert!(batch.is_empty());
                calls += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(calls, 1);
}

#[test]
fn sql_diagnostics_preserve_commit_uncertainty_and_hide_storage_details() {
    use engine::TransactionError;
    use sql_error::SqlState;
    use std::io;

    let wal_full = wal::Error::NoSpace(error::resource::DiskFull);
    let error = crate::into_diagnostic(wal_full.into()).unwrap();
    assert_eq!(error.state, SqlState::DISK_FULL);

    let published = Error::CommitUnknown(Box::new(Error::Io(io::ErrorKind::StorageFull.into())));
    let error = crate::into_diagnostic(published.into()).unwrap();
    assert_eq!(error.state, SqlState::STATEMENT_COMPLETION_UNKNOWN);

    let conflict = || TransactionError::Outcome(TxFailure::StaleWrite);
    let nested = kv_api::Error::Backend(Box::new(conflict()));
    let metadata: error::Error = nested.into();
    assert_eq!(engine::transaction_failure(&metadata), None);
    assert_eq!(crate::into_diagnostic(metadata).unwrap().state, SqlState::INTERNAL_ERROR);

    let uncertain = Error::CommitUnknown(Box::new(Error::Transaction(conflict())));
    let error = crate::into_diagnostic(uncertain.into()).unwrap();
    assert_eq!(error.state, SqlState::STATEMENT_COMPLETION_UNKNOWN);

    let private = Error::Io(io::Error::other("/private/path"));
    let error = crate::into_diagnostic(private.into()).unwrap();
    assert_eq!(error.state, SqlState::INTERNAL_ERROR);
    assert!(error.log_detail().is_some_and(|cause| cause.contains("/private/path")));
    assert!(!error.to_string().contains("/private/path"));
    assert!(!error.message.contains("/private/path"));
    assert!(error.detail.is_none());

    let output = crate::OutputError(io::ErrorKind::BrokenPipe.into());
    assert_eq!(crate::into_diagnostic(output.into()).unwrap_err().kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn unsupported_integer_widths_cannot_replace_a_stored_column() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE widths (n INT)").unwrap();
    query(&mut session, "INSERT INTO widths VALUES (256)").unwrap();
    for ty in ["TINYINT", "MEDIUMINT", "INT UNSIGNED"] {
        for sql in [
            format!("CREATE TABLE invalid (v {ty})"),
            format!("ALTER TABLE widths ADD COLUMN v {ty}"),
            format!("ALTER TABLE widths ALTER COLUMN n TYPE {ty}"),
        ] {
            let error = query(&mut session, &sql).unwrap_err();
            assert_eq!(
                crate::into_diagnostic(error).unwrap().state,
                if ty == "INT UNSIGNED" { sql_error::SqlState::SYNTAX_ERROR } else { sql_error::SqlState::UNDEFINED_OBJECT },
                "{sql}"
            );
        }
    }
    assert_eq!(
        query(&mut session, "SELECT * FROM widths").unwrap(),
        [vec![ScalarValue::integer(256)]]
    );
}

#[test]
fn temporal_inputs_preserve_registered_types_and_reject_invalid_values() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    for (sql, expected) in [
        ("SELECT DATE '2026-12-09'", Oid::DATE),
        ("SELECT TIMESTAMP '2026-12-09 13:45:51.123'", Oid::TIMESTAMP),
        ("SELECT NULL::timestamp", Oid::TIMESTAMP),
    ] {
        let metadata = session.describe_prepared(sql.as_bytes(), &[]).unwrap().unwrap();
        assert_eq!(metadata.columns[0].descriptor.sql_type.oid(), expected);
        let rows = query(&mut session, sql).unwrap();
        assert_eq!(rows[0][0].is_null(), sql.contains("NULL"));
    }
    let invalid = query(&mut session, "SELECT CAST('2026-02-30' AS DATE)").unwrap_err();
    assert_eq!(crate::into_diagnostic(invalid).unwrap().state, sql_error::SqlState::DATETIME_FIELD_OVERFLOW);
    let clock = "SELECT TIME '12:34:56'";
    let metadata = session.describe_prepared(clock.as_bytes(), &[]).unwrap().unwrap();
    assert_eq!(metadata.columns[0].descriptor.sql_type.oid(), Oid::TIME);
    assert_eq!(query(&mut session, clock).unwrap()[0][0].as_bytes().unwrap(), Some(&b"12:34:56"[..]));
    assert!(query(&mut session, "SELECT CAST('00:00:00' AS TIME) LIMIT 0").unwrap().is_empty());
    let invalid = query(&mut session, "SELECT TIME '25:00:00'").unwrap_err();
    assert_eq!(crate::into_diagnostic(invalid).unwrap().state, sql_error::SqlState::DATETIME_FIELD_OVERFLOW);
    for sql in [
        "SELECT CAST(NULL AS DATETIME(3))",
        "SELECT CAST('oops' AS DATETIME)",
    ] {
        let error = query(&mut session, sql).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(error).unwrap().state,
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "{sql}"
        );
    }
    let metadata = session.describe_prepared(b"SELECT $1::timestamp", &[]).unwrap().unwrap();
    assert_eq!(metadata.parameters, [Some(Oid::TIMESTAMP.sql_type())]);
}

#[test]
fn integer_conversion_observes_selection_short_circuit_and_first_error_order() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql: &str| query(&mut session, sql);
    run("CREATE TABLE inputs(id BIGINT PRIMARY KEY, n INT, s VARCHAR(20))").unwrap();
    run("INSERT INTO inputs VALUES (1, 0, 'oops'), (2, 32768, '1')").unwrap();
    let rows = run("SELECT n::int2 FROM inputs WHERE id = 1").unwrap();
    assert_eq!(rows, [vec![ScalarValue::smallint(0)]]);
    for sql in [
        "SELECT CASE WHEN id = 2 THEN FALSE ELSE n::int2 IS NULL END FROM inputs",
        "SELECT id = 1 AND n::int2 IS NULL FROM inputs",
        "SELECT id = 2 OR n::int2 IS NULL FROM inputs",
    ] {
        assert_eq!(run(sql).unwrap().len(), 2, "{sql}");
    }
    // Row one fails in the second expression. Evaluating entire columns
    // independently would incorrectly report row two's range error first.
    let error = run("SELECT n::int2, s::int4 FROM inputs").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::INVALID_TEXT_REPRESENTATION
    );
}

#[test]
fn numeric_projection_preserves_each_rows_scale_and_explicit_typmods() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE numbers(id INT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO numbers VALUES (1), (2)").unwrap();
    let mut rows = Vec::new();
    let sql = b"SELECT CASE WHEN id = 1 THEN 1.50 ELSE 2.375 END, 1.25::numeric(4,1) FROM numbers ORDER BY id";
    session
        .query(sql, None, false, |columns, batch, _| {
        assert_eq!(columns[1].descriptor.sql_type.decimal_parts(), Some((4, 1)));
        rows.extend(batch);
        Ok(())
    })
        .unwrap();
    assert_eq!(rows.len(), 2);
    for (row, expected) in rows.iter().zip(["1.50", "2.375"]) {
        assert_eq!(row[0].as_decimal().unwrap().unwrap().to_sql_text(), expected);
        assert_eq!(row[1].as_decimal().unwrap().unwrap().to_sql_text(), "1.3");
    }
}

#[test]
fn integer_sums_are_typed_before_wire_encoding() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE totals (i int, b bigint)").unwrap();
    let sql = "SELECT sum(i), sum(b) FROM totals";
    let numeric = Oid::NUMERIC.sql_type();
    let execute = |session: &mut Session| {
        let mut rows = Vec::new();
        session
            .query(sql.as_bytes(), None, false, |columns, batch, _| {
            assert_eq!(columns[0].descriptor.sql_type, Oid::INT8.sql_type());
            assert_eq!(columns[1].descriptor.sql_type, numeric);
            rows.extend(batch);
            Ok(())
        })
            .unwrap();
        rows
    };
    assert_eq!(execute(&mut session), [vec![ScalarValue::NULL, ScalarValue::NULL]]);
    query(&mut session, "INSERT INTO totals VALUES (2147483647,9223372036854775807), (1,1)").unwrap();
    let rows = execute(&mut session);
    let [row] = rows.as_slice() else { panic!("one aggregate row") };
    assert_eq!(row[0], ScalarValue::bigint(2147483648));
    assert_eq!(row[1].as_decimal().unwrap().unwrap().to_sql_text(), "9223372036854775808");
}

#[test]
fn prepared_numeric_constraints_apply_per_use_including_null_results() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let sql = b"SELECT $1::numeric(9,2), $1::numeric(10,3)";
    let metadata = session.describe_prepared(sql, &[]).unwrap().unwrap();
    let numeric = Oid::NUMERIC.sql_type();
    assert_eq!(metadata.parameters, [Some(numeric.clone())]);
    let expected = [SqlType::numeric(9, 2).unwrap(), SqlType::numeric(10, 3).unwrap()];
    assert_eq!(metadata.columns.len(), expected.len());
    for (column, ty) in metadata.columns.iter().zip(&expected) {
        assert_eq!(&column.descriptor.sql_type, ty);
    }
    let value = ScalarValue::decimal_with_type(
        &numeric, values::Decimal::from_sql_text(b"1.235").unwrap(),
    ).unwrap();
    for value in [value, ScalarValue::NULL] {
        let mut rows = Vec::new();
        session.query(sql, Some((&metadata, std::slice::from_ref(&value))), false, |columns, batch, _| {
            for (column, ty) in columns.iter().zip(&expected) {
                assert_eq!(&column.descriptor.sql_type, ty);
            }
            rows.extend(batch);
            Ok(())
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), expected.len());
        for ((result, ty), text) in rows[0].iter().zip(&expected).zip(["1.24", "1.235"]) {
            result.validate_type(ty).unwrap();
            assert_eq!(
                result.as_decimal().unwrap().map(|decimal| decimal.to_sql_text()),
                (!value.is_null()).then(|| text.to_owned()),
            );
        }
    }
}

#[test]
fn sql_body_resolves_its_own_signature_and_checks_other_calls() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    let invalid =
        "CREATE FUNCTION countdown(n int) RETURNS int LANGUAGE sql AS 'SELECT missing(n)'";
    let err = crate::into_diagnostic(query(&mut s, invalid).unwrap_err()).unwrap();
    assert_eq!(err.state, sql_error::SqlState::UNDEFINED_FUNCTION);
    query(
        &mut s,
        "CREATE FUNCTION countdown(n int) RETURNS int LANGUAGE sql AS
         'SELECT CASE WHEN n = 0 THEN 0 ELSE countdown(n - 1) + 1 END'",
    )
    .unwrap();
    let err = crate::into_diagnostic(query(&mut s, "SELECT countdown(100)").unwrap_err()).unwrap();
    assert_eq!(err.state, sql_error::SqlState::STATEMENT_TOO_COMPLEX);
    assert_eq!(
        query(&mut s, "SELECT countdown(3)").unwrap(),
        [vec![ScalarValue::integer(3)]]
    );
}

#[test]
fn sql_body_composite_arguments_expand_in_values_and_stay_whole_in_calls() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE pairs(x int, y int)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION store_pair(p pairs) RETURNS void LANGUAGE sql AS
        'INSERT INTO pairs VALUES (p.*)'",
    )
    .unwrap();
    query(
        &mut s,
        "CREATE FUNCTION forward_pair(p pairs) RETURNS void LANGUAGE sql AS
        'SELECT store_pair(forward_pair.p.*)'",
    )
    .unwrap();
    query(&mut s, "SELECT forward_pair(ROW(3, 4))").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION total(pairs) RETURNS int LANGUAGE sql AS
        'SELECT $1.x + $1.y'",
    )
    .unwrap();
    assert_eq!(
        query(&mut s, "SELECT p.total FROM pairs p").unwrap(),
        [vec![ScalarValue::integer(7)]]
    );
    query(&mut s, "ALTER TABLE pairs ADD COLUMN total integer").unwrap();
    assert_eq!(
        query(&mut s, "SELECT p.total, total(p) FROM pairs p").unwrap(),
        [vec![ScalarValue::NULL, ScalarValue::integer(7)]]
    );
}

#[test]
fn sql_body_maps_named_write_arguments_to_their_declared_slots() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE log_values(x int, y int)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION log_pair(a int, b int) RETURNS void LANGUAGE sql AS
         'INSERT INTO log_values VALUES (b, a + b) RETURNING x'",
    )
    .unwrap();
    query(&mut s, "SELECT log_pair(3, 7)").unwrap();
    assert_eq!(
        query(&mut s, "SELECT * FROM log_values").unwrap(),
        [vec![ScalarValue::integer(7), ScalarValue::integer(10)]]
    );
}

#[test]
fn sql_body_calls_procedures_with_named_defaults_and_nested_writes() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE entries(x int, y int, z int)").unwrap();
    query(
        &mut s,
        "CREATE PROCEDURE log_entry(x int, y int default 4, z int default 6)
         LANGUAGE sql AS 'INSERT INTO entries VALUES (x, y, z)'",
    )
    .unwrap();
    query(
        &mut s,
        "CREATE PROCEDURE log_twice(n int) LANGUAGE sql AS
         'CALL log_entry(n); CALL log_entry(z => 9, x => $1 + 1)'",
    )
    .unwrap();
    query(&mut s, "CALL log_twice(2)").unwrap();
    assert_eq!(
        query(&mut s, "SELECT * FROM entries ORDER BY x").unwrap(),
        [[2, 4, 6], [3, 4, 9]].map(|r| r.map(ScalarValue::integer).to_vec())
    );
    query(
        &mut s,
        "CREATE PROCEDURE log_fail() LANGUAGE sql AS
         'CALL log_entry(42); INSERT INTO entries VALUES (1/0, 1, 1)'",
    )
    .unwrap();
    let err = query(&mut s, "CALL log_fail()").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DIVISION_BY_ZERO
    );
    assert_eq!(query(&mut s, "SELECT * FROM entries").unwrap().len(), 2);
}

#[test]
fn sql_body_output_positions_are_typed_but_only_inputs_are_executed() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(
        &mut s,
        "CREATE PROCEDURE subtract(OUT x int, IN a int, INOUT b int)
         LANGUAGE sql AS 'SELECT a - b, b + 1'",
    )
    .unwrap();
    assert_eq!(
        query(&mut s, "CALL subtract(b => 2, x => 1/0, a => 9)").unwrap(),
        [vec![ScalarValue::integer(7), ScalarValue::integer(3)]]
    );
    let err = query(&mut s, "CALL subtract(1.0/0.0, 9, 2)").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::UNDEFINED_FUNCTION
    );
    query(&mut s, "DROP PROCEDURE subtract(int, int, int)").unwrap();
}

#[test]
fn sql_body_atomic_insert_tracks_columns_across_renames() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE entries(x int, y int)").unwrap();
    query(
        &mut s,
        "CREATE PROCEDURE log_atomic(v int) LANGUAGE SQL
         BEGIN ATOMIC INSERT INTO entries(y,x) VALUES (v, 4); END",
    )
    .unwrap();
    query(&mut s, "ALTER TABLE entries RENAME COLUMN y TO z").unwrap();
    query(&mut s, "ALTER TABLE entries RENAME TO logs").unwrap();
    query(&mut s, "CALL log_atomic(8)").unwrap();
    assert_eq!(
        query(&mut s, "SELECT x,z FROM logs").unwrap(),
        [vec![ScalarValue::integer(4), ScalarValue::integer(8)]]
    );
    let err = query(&mut s, "DROP TABLE logs").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
    query(&mut s, "DROP PROCEDURE log_atomic").unwrap();
    query(&mut s, "DROP TABLE logs").unwrap();
}

#[test]
fn sql_body_atomic_selects_preserve_dependencies_and_evaluate_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE inputs(n int)").unwrap();
    query(&mut s, "INSERT INTO inputs VALUES (5)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION check_value(v int) RETURNS int LANGUAGE sql
         BEGIN ATOMIC ;;SELECT n / v FROM inputs;; RETURN v + 1; END",
    )
    .unwrap();
    query(&mut s, "ALTER TABLE inputs RENAME COLUMN n TO amount").unwrap();
    assert_eq!(
        query(&mut s, "SELECT check_value(4)").unwrap(),
        [vec![ScalarValue::integer(5)]]
    );
    let err = query(&mut s, "SELECT check_value(0)").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DIVISION_BY_ZERO
    );
    let err = query(&mut s, "DROP TABLE inputs").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
}

#[test]
fn sql_body_insert_select_binds_named_and_positional_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE inputs(n int)").unwrap();
    query(&mut s, "INSERT INTO inputs VALUES (2), (3)").unwrap();
    query(&mut s, "CREATE TABLE sums(n int)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION collect_sums(x int, y int) RETURNS void LANGUAGE SQL
         BEGIN ATOMIC INSERT INTO sums SELECT n + $2 - x FROM inputs; END",
    )
    .unwrap();
    query(&mut s, "ALTER TABLE inputs RENAME COLUMN n TO amount").unwrap();
    query(&mut s, "ALTER TABLE sums RENAME TO totals").unwrap();
    query(&mut s, "SELECT collect_sums(1, 8)").unwrap();
    assert_eq!(
        query(&mut s, "SELECT n FROM totals ORDER BY n").unwrap(),
        [
            vec![ScalarValue::integer(9)],
            vec![ScalarValue::integer(10)]
        ]
    );
    for table in ["inputs", "totals"] {
        let err = query(&mut s, &format!("DROP TABLE {table}")).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(err).unwrap().state,
            sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
        );
    }
}

#[test]
fn sql_body_discard_temporary_is_transactional_and_follows_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TEMP SEQUENCE counters").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION take_number() RETURNS bigint RETURN nextval('counters')",
    )
    .unwrap();
    query(&mut s, "BEGIN").unwrap();
    query(&mut s, "DISCARD TEMP").unwrap();
    query(&mut s, "ROLLBACK").unwrap();
    assert_eq!(
        query(&mut s, "SELECT take_number()").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut s, "DISCARD TEMPORARY").unwrap();
    let err = query(&mut s, "SELECT take_number()").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::UNDEFINED_FUNCTION
    );
    query(&mut s, "CREATE TEMP SEQUENCE counters").unwrap();
}

#[test]
fn sql_body_default_calls_track_replacements_and_reject_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(
        &mut s,
        "CREATE FUNCTION first_value_of(x int DEFAULT 1) RETURNS int LANGUAGE SQL AS 'SELECT x'",
    )
    .unwrap();
    query(&mut s, "CREATE FUNCTION second_value_of(y int DEFAULT first_value_of()) RETURNS int LANGUAGE SQL AS 'SELECT y'").unwrap();
    assert_eq!(
        query(&mut s, "SELECT second_value_of()").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut s, "CREATE OR REPLACE FUNCTION first_value_of(x int DEFAULT 2) RETURNS int LANGUAGE SQL AS 'SELECT x'").unwrap();
    assert_eq!(
        query(&mut s, "SELECT second_value_of()").unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
    query(&mut s, "CREATE OR REPLACE FUNCTION first_value_of(x int DEFAULT second_value_of()) RETURNS int LANGUAGE SQL AS 'SELECT x'").unwrap_err();
    let err = query(&mut s, "DROP FUNCTION first_value_of(int)").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
}

#[test]
fn sql_body_merge_keeps_action_columns_and_source_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(
        &mut s,
        "CREATE TABLE outputs(id int, amount int, price int, unused int)",
    )
    .unwrap();
    query(&mut s, "INSERT INTO outputs VALUES (1,0,0,0)").unwrap();
    query(&mut s, "CREATE TABLE inputs(id int, n int)").unwrap();
    query(&mut s, "INSERT INTO inputs VALUES (1,4), (2,5)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION sync_values() RETURNS void LANGUAGE SQL BEGIN ATOMIC
        MERGE INTO outputs t USING inputs s ON t.id=s.id
        WHEN MATCHED THEN UPDATE SET amount=s.n
        WHEN NOT MATCHED THEN INSERT(id,price) VALUES(s.id,s.n); END",
    )
    .unwrap();
    let err = query(
        &mut s,
        "ALTER TABLE outputs ALTER COLUMN amount TYPE bigint",
    )
    .unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::FEATURE_NOT_SUPPORTED
    );
    let err = query(&mut s, "ALTER TABLE outputs DROP COLUMN price").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
    query(&mut s, "ALTER TABLE outputs DROP COLUMN unused").unwrap();
    query(&mut s, "ALTER TABLE inputs RENAME COLUMN n TO quantity").unwrap();
    query(&mut s, "SELECT sync_values()").unwrap();
    assert_eq!(
        query(&mut s, "SELECT amount, price FROM outputs ORDER BY id").unwrap(),
        [
            vec![ScalarValue::integer(4), ScalarValue::integer(0)],
            vec![ScalarValue::NULL, ScalarValue::integer(5)]
        ]
    );
}

#[test]
fn sql_body_deferred_validation_keeps_signature_checks_and_executes_ddl_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "SET check_function_bodies = off").unwrap();
    let err = query(
        &mut s,
        "CREATE FUNCTION invalid(x cstring) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::INVALID_FUNCTION_DEFINITION
    );
    query(
        &mut s,
        "CREATE FUNCTION read_value() RETURNS int LANGUAGE sql AS 'SELECT x FROM later'",
    )
    .unwrap();
    query(
        &mut s,
        "CREATE FUNCTION init_value() RETURNS void LANGUAGE sql AS
         'CREATE TABLE later(x int); INSERT INTO later VALUES (7)'",
    )
    .unwrap();
    query(&mut s, "RESET check_function_bodies").unwrap();
    query(&mut s, "SELECT init_value()").unwrap();
    assert_eq!(
        query(&mut s, "SELECT read_value()").unwrap(),
        [vec![ScalarValue::integer(7)]]
    );
}

#[test]
fn sql_functions_and_procedures_resolve_before_execution() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    let function = "CREATE FUNCTION f() RETURNS INT RETURN 1";
    crate::parse_statement(function.as_bytes(), crate::StackBounds { low: 0, high: usize::MAX }, Default::default())
        .unwrap_or_else(|_| panic!("failed to parse {function}"));
    query(&mut session, function).unwrap();
    assert_eq!(query(&mut session, "SELECT f()").unwrap(), [vec![ScalarValue::integer(1)]]);

    for (source, state) in [
        ("CREATE PROCEDURE p() BEGIN INSERT INTO sample VALUES (1); END", sql_error::SqlState::SYNTAX_ERROR),
        ("CALL p()", sql_error::SqlState::UNDEFINED_FUNCTION),
    ] {
        let error = crate::into_diagnostic(query(&mut session, source).unwrap_err()).unwrap();
        assert_eq!(error.state, state, "{source}");
    }
    query(&mut session, "CREATE PROCEDURE p() AS 'SELECT 1' LANGUAGE SQL").unwrap();
    query(&mut session, "CALL p()").unwrap();
    query(&mut session, "DROP PROCEDURE p()").unwrap();
    for source in ["DO 1", "SIGNAL SQLSTATE '45000'"] {
        let invalid = query(&mut session, source).unwrap_err();
        assert_eq!(crate::into_diagnostic(invalid).unwrap().state, sql_error::SqlState::SYNTAX_ERROR);
    }
}

#[test]
fn regproc_text_and_wire_labels_follow_the_execution_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let sql = format!("SELECT oid::regproc, oid::regproc::text, concat(oid::regproc) FROM pg_proc WHERE oid={}", procedure::INT4EQ);
    let sql = sql.as_bytes();
    let prepared = session.describe_prepared(sql, &[]).unwrap().unwrap();
    let check = |session: &mut Session, name: &str| {
        let mut count = 0;
        session.query(sql, Some((&prepared, &[])), false, |columns, rows, _| {
            for row in rows {
                assert_eq!(row[0].as_i64().unwrap(), Some(procedure::INT4EQ.into()));
                assert_eq!(columns[0].procedure_label(procedure::INT4EQ)?, name);
                assert_eq!(row[1], crate::system_view::text(name));
                assert_eq!(row[2], row[1]);
                count += 1;
            }
            Ok(())
        }).unwrap();
        assert_eq!(count, 1);
    };
    check(&mut session, "int4eq");
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    database(engine).edit(&engine.catalog_transaction(tx), &engine.catalog_snapshot(tx).unwrap())
        .rename_procedure_for_test(procedure::INT4EQ, "renamed_eq").unwrap();
    check(&mut session, "renamed_eq");
    assert_eq!(query(&mut session, "SELECT 'renamed_eq'::regproc::text").unwrap(),
        [vec![crate::system_view::text("renamed_eq")]]);
    for (name, label) in [
        ("abs", "pg_catalog.abs"),
        ("select", "\"select\""),
        ("MiXeD\"Name", "\"MiXeD\"\"Name\""),
    ] {
        let transaction = session.active.as_ref().unwrap();
        database(engine).edit(&engine.catalog_transaction(transaction), &engine.catalog_snapshot(transaction).unwrap())
            .rename_procedure_for_test(procedure::INT4EQ, name).unwrap();
        check(&mut session, label);
    }
    query(&mut session, "ROLLBACK").unwrap();
    check(&mut session, "int4eq");
}

#[test]
fn session_calls_use_catalog_expressions_and_publish_only_after_success() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let current = "SELECT current_setting('application_name')";
    let expected = [vec![crate::system_view::text("ok")]];
    let sql = b"SELECT set_config('application_name',lower($1) || $2,$3)";
    let prepared = session.describe_prepared(sql, &[]).unwrap().unwrap();
    assert_eq!(prepared.parameters, [Oid::TEXT, Oid::TEXT, Oid::BOOL].map(|oid| Some(oid.sql_type())));
    assert_eq!(query(&mut session, current).unwrap(), [vec![crate::system_view::text("")]]);
    let values = [crate::system_view::text("O"), crate::system_view::text("k"), ScalarValue::boolean(false)];
    session.query(sql, Some((&prepared, &values)), false, |_, _, _| Ok(())).unwrap();
    assert_eq!(query(&mut session, current).unwrap(), expected);
    assert!(query(&mut session, "SELECT set_config('application_name','bad',false), 1/0").is_err());
    assert_eq!(query(&mut session, current).unwrap(), expected);

    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let db = database(engine);
    let transaction = engine.catalog_transaction(tx);
    db.edit(&transaction, &engine.catalog_snapshot(tx).unwrap())
        .rename_procedure_for_test(procedure::CURRENT_SETTING, "renamed_setting").unwrap();
    assert_eq!(query(&mut session, "SELECT upper(renamed_setting('application_name'))").unwrap(),
        [vec![crate::system_view::text("OK")]]);
    let tx = session.active.as_ref().unwrap();
    db.edit(&engine.catalog_transaction(tx), &engine.catalog_snapshot(tx).unwrap())
        .replace_operator_procedure_for_test(Oid(654), procedure::INT4EQ).unwrap();
    let sql = "SELECT set_config('application_name',renamed_setting('application_name') || 'bad',false)";
    assert!(query(&mut session, sql).is_err());
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, current).unwrap(), expected);
}

#[test]
fn connection_settings_survive_only_successful_delivery_and_writes() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut first = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut second = Session::new(instance.main, config, || false, 2);
    first.register_backend(21);
    first.startup_parameter("application_name", "first").unwrap();
    second.register_backend(34);
    second.startup_parameter("application_name", "second").unwrap();
    let sql = b"SELECT pg_backend_pid(), current_setting('application_name')";
    let prepared = first.describe_prepared(sql, &[]).unwrap().unwrap();
    for (session, client, name) in [(&mut first, 21, "first"), (&mut second, 34, "second")] {
        let mut rows = Vec::new();
        session.query(sql, Some((&prepared, &[])), false, |_, batch, _| {
            rows.extend(batch);
            Ok(())
        }).unwrap();
        assert_eq!(rows, [vec![ScalarValue::integer(client), text(name)]]);
    }

    let current = "SELECT current_setting('application_name')";
    let write = b"SELECT set_config('application_name', 'dropped', false)";
    let error = first.query(write, None, false, |_, batch, _| {
        if batch.is_empty() { Err(sql_error::invalid_row()) } else { Ok(()) }
    });
    assert!(error.is_err());
    assert_eq!(query(&mut first, current).unwrap(), [vec![text("first")]]);
    let system_view = "SELECT set_config('application_name','system',false), current_setting('application_name')
        FROM pg_settings WHERE name='port'";
    assert_eq!(query(&mut first, system_view).unwrap(), [vec![text("system"), text("system")]]);
    query(&mut first, "CREATE TABLE apps(id int PRIMARY KEY, application text)").unwrap();
    let insert = b"INSERT INTO apps VALUES (1, set_config('application_name', $1 || concat(65::regproc), false))";
    let description = first.describe_prepared(insert, &[]).unwrap().unwrap();
    assert_eq!(query(&mut first, current).unwrap(), [vec![text("system")]]);
    let insert = |session: &mut Session, value: &str| {
        session.query(insert, Some((&description, &[text(value)])), false, |_, _, _| Ok(()))
    };
    insert(&mut first, "ok-").unwrap();
    assert!(insert(&mut first, "duplicate-").is_err());
    assert_eq!(query(&mut first, "SELECT application FROM apps").unwrap(), [vec![text("ok-int4eq")]]);
    assert_eq!(query(&mut first, current).unwrap(), [vec![text("ok-int4eq")]]);
    assert_eq!(query(&mut second, current).unwrap(), [vec![text("second")]]);

    let write = b"INSERT INTO apps SELECT $1::int4, lower($2::text)";
    let prepared = first.describe_prepared(write, &[]).unwrap().unwrap();
    let values = [ScalarValue::integer(2), text("NEXT")];
    first.query(write, Some((&prepared, &values)), false, |_, _, _| Ok(())).unwrap();
    assert_eq!(query(&mut first, "SELECT application FROM apps WHERE id=2").unwrap(), [vec![text("next")]]);
}

#[test]
fn session_functions_follow_the_current_search_path() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let select = "SELECT current_schema(), concat(65::regproc)";
    let instance = Instance::open(directory.path()).unwrap();
    let mut session = Session::new(instance.main, config, || false, 1);
    query(&mut session, "CREATE SCHEMA reporting").unwrap();
    assert_eq!(query(&mut session, select).unwrap(), [vec![text("public"), text("int4eq")]]);
    query(&mut session, "SET search_path TO missing, reporting, public").unwrap();
    assert_eq!(query(&mut session, select).unwrap(), [vec![text("reporting"), text("int4eq")]]);
    query(&mut session, "SET search_path TO missing").unwrap();
    assert_eq!(query(&mut session, select).unwrap(), [vec![ScalarValue::NULL, text("int4eq")]]);
}

#[test]
fn write_conflict_retries_without_observing_unpublished_settings() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut owner = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    query(&mut owner, "CREATE TABLE apps(id int PRIMARY KEY, application text)").unwrap();
    query(&mut owner, "BEGIN").unwrap();
    query(&mut owner, "INSERT INTO apps VALUES (2, 'held')").unwrap();

    // The first row stages a change. The second row conflicts, so the
    // enclosing statement retries both writes from the published environment.
    let task = std::thread::spawn(move || {
        let insert = b"INSERT INTO apps VALUES
            (1, set_config('application_name', current_setting('application_name') || $1, false)),
            (2, current_setting('application_name'))";
        let metadata = waiter.describe_prepared(insert, &[]).unwrap().unwrap();
        waiter.query(insert, Some((&metadata, &[text("x")])), false, |_, _, _| Ok(())).unwrap();
        query(&mut waiter, "SELECT current_setting('application_name')").unwrap()
    });
    let blocked = wait_for_conflict(&instance, &task);
    query(&mut owner, "ROLLBACK").unwrap();
    assert_eq!(task.join().unwrap(), [vec![text("x")]]);
    assert!(blocked);
    assert_eq!(query(&mut owner, "SELECT application FROM apps ORDER BY id").unwrap(),
        [vec![text("x")], vec![text("x")]]);
}

#[test]
fn nested_settings_restart_with_the_write_attempt() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut owner = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    query(&mut owner, "CREATE TABLE apps(id int PRIMARY KEY, application text)").unwrap();
    query(&mut owner, "CREATE FUNCTION bump_app() RETURNS text LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM set_config('application_name', current_setting('application_name') || 'x', false);
            RETURN current_setting('application_name');
        END $$").unwrap();
    query(&mut owner, "BEGIN").unwrap();
    query(&mut owner, "INSERT INTO apps VALUES (2, 'held')").unwrap();
    let task = std::thread::spawn(move || {
        query(&mut waiter, "INSERT INTO apps VALUES
            (1, bump_app()), (2, current_setting('application_name'))").unwrap();
        query(&mut waiter, "SELECT current_setting('application_name')").unwrap()
    });
    let blocked = wait_for_conflict(&instance, &task);
    query(&mut owner, "ROLLBACK").unwrap();
    assert!(blocked);
    assert_eq!(task.join().unwrap(), [vec![text("x")]]);
    assert_eq!(query(&mut owner, "SELECT application FROM apps ORDER BY id").unwrap(),
        [vec![text("x")], vec![text("x")]]);
}

#[test]
fn cancellation_and_timeouts_discard_staged_settings() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let signal = Arc::new(AtomicBool::new(false));
    let cancelled = signal.clone();
    let mut session = Session::new(instance.main, config, move || cancelled.load(Ordering::Acquire), 1);
    session.register_backend(1);
    session.startup_parameter("application_name", "reader").unwrap();
    let select = "SELECT set_config('application_name','cancelled',false)";
    let result = session.query(select.as_bytes(), None, false, |_, rows, _| {
        if !rows.is_empty() {
            signal.store(true, Ordering::Release);
        }
        Ok(())
    });
    let error = result.err().expect("cancel after the first output");
    assert_eq!(error.downcast_ref::<executor::ReadInterruption>(), Some(&executor::ReadInterruption::Cancelled));
    let system_view = "SELECT set_config('application_name','system', false) FROM pg_settings WHERE name='port'";
    let error = query(&mut session, system_view).unwrap_err();
    assert_eq!(error.downcast_ref::<executor::ReadInterruption>(), Some(&executor::ReadInterruption::Cancelled));
    signal.store(false, Ordering::Release);
    query(&mut session, "SET statement_timeout='10ms'").unwrap();
    let error = session.query(select.as_bytes(), None, false, |_, rows, _| {
        if !rows.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(())
    }).err().expect("timeout before publishing settings");
    assert_eq!(error.downcast_ref::<executor::ReadInterruption>(), Some(&executor::ReadInterruption::TimedOut));
    query(&mut session, "RESET statement_timeout").unwrap();
    assert_eq!(query(&mut session, "SELECT current_setting('application_name')").unwrap(),
        [vec![crate::system_view::text("reader")]]);
}

fn wait_for_conflict<T>(instance: &Instance, task: &std::thread::JoinHandle<T>) -> bool {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(10);
    while !task.is_finished() && Instant::now() < deadline {
        if instance.main.engine().blocking_clients(2).contains(&1) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn waiting_select_rebinds_functions_before_staging_settings() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut owner = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    query(&mut owner, "CREATE TABLE apps(id int PRIMARY KEY)").unwrap();
    query(&mut owner, "INSERT INTO apps VALUES (1)").unwrap();
    query(&mut owner, "BEGIN").unwrap();
    query(&mut owner, "LOCK TABLE apps IN ACCESS EXCLUSIVE MODE").unwrap();
    let engine = instance.main.engine();
    let transaction = owner.active.as_ref().unwrap();
    database(engine).edit(&engine.catalog_transaction(transaction), &engine.catalog_snapshot(transaction).unwrap())
        .rename_procedure_for_test(procedure::LOWER, "visible_after_wait").unwrap();
    let task = std::thread::spawn(move || {
        query(&mut waiter, "SELECT set_config('application_name',
            current_setting('application_name') || visible_after_wait('X'), false) FROM apps")
    });
    let blocked = wait_for_conflict(&instance, &task);
    query(&mut owner, "COMMIT").unwrap();
    assert!(blocked);
    assert_eq!(task.join().unwrap().unwrap(), [vec![text("x")]]);
}

#[test]
fn insert_values_rebinds_after_a_target_lock_wait() {
    use crate::system_view::text;
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut owner = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    query(&mut owner, "CREATE TABLE dst(id int PRIMARY KEY, label text)").unwrap();
    query(&mut owner, "BEGIN").unwrap();
    query(&mut owner, "LOCK TABLE dst IN ACCESS EXCLUSIVE MODE").unwrap();
    let engine = instance.main.engine();
    let transaction = owner.active.as_ref().unwrap();
    database(engine).edit(&engine.catalog_transaction(transaction), &engine.catalog_snapshot(transaction).unwrap())
        .rename_procedure_for_test(procedure::LOWER, "visible_after_wait").unwrap();
    let task = std::thread::spawn(move || {
        query(&mut waiter, "INSERT INTO dst VALUES (1, visible_after_wait('X'))")
    });
    let blocked = wait_for_conflict(&instance, &task);
    query(&mut owner, "COMMIT").unwrap();
    assert!(blocked);
    task.join().unwrap().unwrap();
    assert_eq!(query(&mut owner, "SELECT label FROM dst").unwrap(), [vec![text("x")]]);
}

#[test]
fn sql_body_set_returning_placement_precedes_writes() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE series_test(i int)").unwrap();
    query(&mut s, "INSERT INTO series_test VALUES(8)").unwrap();
    for statement in [
        "SELECT sum(generate_series(1,2))",
        "SELECT min(generate_series(1,2)) OVER ()",
        "SELECT CASE WHEN false THEN generate_series(1,2) ELSE 0 END",
        "SELECT 1 LIMIT generate_series(1,2)",
        "UPDATE series_test SET i = generate_series(1,2)",
        "INSERT INTO series_test VALUES(1) RETURNING generate_series(1,2)",
    ] {
        let err = query(&mut s, statement).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(err).unwrap().state,
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "{statement}"
        );
    }
    assert_eq!(
        query(&mut s, "SELECT i FROM series_test").unwrap(),
        [vec![ScalarValue::integer(8)]]
    );
}

#[test]
fn sql_body_window_and_grouping_set_cardinality() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    let rows = query(
        &mut s,
        "SELECT count(*) OVER (), generate_series(1,3) FROM (VALUES(1),(2)) v(a)",
    )
    .unwrap();
    assert_eq!(rows.len(), 6);
    assert!(rows.iter().all(|row| row[0] == ScalarValue::bigint(2)));
    let rows = query(
        &mut s,
        "SELECT a, generate_series(1,2) g, count(*) FROM (VALUES(1),(2)) v(a)
         GROUP BY CUBE(a,g) ORDER BY a,g",
    )
    .unwrap();
    assert_eq!(rows.len(), 9);
    assert_eq!(
        rows.last().unwrap(),
        &vec![ScalarValue::NULL, ScalarValue::NULL, ScalarValue::bigint(4)]
    );
}

#[test]
fn sql_body_rows_from_pads_each_function_before_ordinality() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    let result = query(
        &mut s,
        "SELECT * FROM ROWS FROM(unnest(ARRAY[4,5], ARRAY[8]), generate_series(7,7))
         WITH ORDINALITY AS t(a,b,c,n)",
    )
    .unwrap();
    assert_eq!(
        result,
        [
            vec![
                ScalarValue::integer(4),
                ScalarValue::integer(8),
                ScalarValue::integer(7),
                ScalarValue::bigint(1)
            ],
            vec![
                ScalarValue::integer(5),
                ScalarValue::NULL,
                ScalarValue::NULL,
                ScalarValue::bigint(2)
            ]
        ]
    );
    assert!(query(
        &mut s,
        "SELECT * FROM ROWS FROM(generate_series(2,1), generate_series(3,0))",
    )
    .unwrap()
    .is_empty());
}

#[test]
fn sql_body_rows_from_rescans_only_correlated_members() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE SEQUENCE scan_sequence").unwrap();
    query(&mut s, "CREATE FUNCTION scan_once() RETURNS SETOF bigint LANGUAGE SQL AS 'SELECT nextval(''scan_sequence'')'").unwrap();
    let rows = query(&mut s, "SELECT * FROM (VALUES (1),(2)) v(r), ROWS FROM(scan_once(), generate_series(1,r)) AS t(n,i)").unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0][1], ScalarValue::bigint(1));
    assert_eq!(rows[1][1], ScalarValue::bigint(1));
    assert_eq!(rows[2][1], ScalarValue::NULL);
    assert_eq!(rows[2][2], ScalarValue::integer(2));
}

#[test]
fn sql_body_range_view_tracks_fields_across_row_type_changes() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE shape(id int, removed int, n int)").unwrap();
    query(&mut s, "ALTER TABLE shape DROP COLUMN removed").unwrap();
    query(&mut s, "INSERT INTO shape VALUES (1,3)").unwrap();
    query(
        &mut s,
        "CREATE FUNCTION shapes() RETURNS SETOF shape AS 'SELECT * FROM shape' LANGUAGE SQL STABLE",
    )
    .unwrap();
    query(&mut s, "CREATE VIEW saved_rows AS SELECT * FROM ROWS FROM(shapes(),generate_series(7,7)) WITH ORDINALITY").unwrap();
    query(&mut s, "ALTER TABLE shape ADD COLUMN extra text").unwrap();
    assert_eq!(
        query(&mut s, "SELECT * FROM saved_rows").unwrap(),
        [vec![
            ScalarValue::integer(1),
            ScalarValue::integer(3),
            ScalarValue::integer(7),
            ScalarValue::bigint(1)
        ]]
    );
    let err = query(&mut s, "ALTER TABLE shape DROP COLUMN n").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
}

#[test]
fn sql_body_returning_completes_writes_before_limit() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut s = Session::new(instance.main, config, || false, 1);
    query(&mut s, "CREATE TABLE written(i int)").unwrap();
    query(&mut s, "CREATE FUNCTION write_two(int) RETURNS SETOF int AS 'INSERT INTO written VALUES ($1),($1+1) RETURNING i' LANGUAGE SQL").unwrap();
    assert_eq!(
        query(&mut s, "SELECT write_two(5) LIMIT 1").unwrap(),
        [vec![ScalarValue::integer(5)]]
    );
    assert_eq!(
        query(&mut s, "SELECT i FROM written ORDER BY i").unwrap(),
        [vec![ScalarValue::integer(5)], vec![ScalarValue::integer(6)]]
    );
}

#[test]
fn view_depth_limit_does_not_affect_the_next_statement() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    query(&mut session, "CREATE TABLE v0(id INT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO v0 VALUES (7)").unwrap();
    for i in 1..=32 {
        query(&mut session, &format!("CREATE VIEW v{i} AS SELECT id FROM v{}", i - 1)).unwrap();
    }
    let err = query(&mut session, "SELECT id FROM v32").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED);
    assert_eq!(query(&mut session, "SELECT id FROM v1").unwrap(), vec![vec![ScalarValue::integer(7)]]);
}
