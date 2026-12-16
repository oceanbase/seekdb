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
use row_data::Value;
use std::path::Path;
use std::sync::Arc;
use variables::instance::Config;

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
        let directory = StorageDirectory::open(path, create)?;
        let kv = if directory.can_create_metadata() {
            KVStore::open(path.join("kv"))
        } else {
            KVStore::open_existing(path.join("kv"))
        }
        .map_err(kv_api::Error::from)?;
        let main = RowStore::from_directory(directory, Store::new(kv.clone()))?;
        catalog::ClusterCatalog.initialize(main.engine().as_ref()).map_err(|e| Error::Io(std::io::Error::other(format!("{e:?}"))))?;
        Ok(Self { main, kv })
    }
}

pub(super) fn run_ddl<T>(
    engine: &engine::StorageEngine,
    statement: impl FnOnce(::ddl::Ddl<engine::CatalogTransaction<'_>>) -> Result<T, error::Error>,
) -> Result<T, error::Error> {
    run_in(engine, database(engine), statement)
}

pub(super) fn database(engine: &engine::StorageEngine) -> catalog::DatabaseCatalog<'_> {
    catalog::ClusterCatalog.database(&engine.snapshot(None).unwrap(), catalog::DEFAULT_DATABASE).unwrap()
}

pub(super) fn run_in<T>(
    engine: &engine::StorageEngine,
    catalog: catalog::DatabaseCatalog<'_>,
    statement: impl FnOnce(::ddl::Ddl<engine::CatalogTransaction<'_>>) -> Result<T, error::Error>,
) -> Result<T, error::Error> {
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    match statement(::ddl::Ddl::in_transaction(catalog, engine.catalog_transaction(&tx))) {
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

pub(super) fn query(session: &mut Session, sql: &str) -> Result<Vec<Vec<Value>>, error::Error> {
    let mut rows = Vec::new();
    session.query(sql.as_bytes(), None, false, |_, batch, _| {
        rows.extend(batch);
        Ok(())
    })?;
    Ok(rows)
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
        [vec![Value::Signed(1)]]
    );
}

#[test]
fn index_snapshot_survives_main_wal_recycling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let payload = Value::Binary([0, 0xff].repeat(512 * 1024).into());
    {
        let db = Instance::open(dir.path()).unwrap();
        let mut writer = Session::new(db.main.clone(), config.clone(), || false, 1);
        let mut old = Session::new(db.main.clone(), config.clone(), || false, 2);
        let mut write = |sql| query(&mut writer, sql).unwrap();
        let mut read = |sql| query(&mut old, sql);
        write("CREATE TABLE events(id BIGINT PRIMARY KEY, amount BIGINT)");
        write("INSERT INTO events VALUES (1, 10)");
        write("CREATE UNIQUE INDEX by_amount ON events(amount)");
        write("CREATE TABLE payloads(id BIGINT PRIMARY KEY, data LONGBLOB)");
        read("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();
        read("START TRANSACTION").unwrap();
        assert_eq!(
            read("SELECT amount FROM events WHERE id=1").unwrap(),
            [vec![Value::Signed(10)]]
        );
        write("UPDATE events SET amount=11 WHERE id=1");

        // Only progress on the main WAL proves the reader outlived its redo.
        let insert = b"INSERT INTO payloads VALUES (?, ?)";
        let prepared = writer.describe_prepared(insert, &[]).unwrap();
        for id in 1..=20 {
            let values = [Value::Signed(id), payload.clone()];
            writer
                .query(insert, Some((&prepared, &values)), false, |_, _, _| Ok(()))
                .unwrap();
        }
        assert!(
            db.main.engine().checkpoint().unwrap() > 0,
            "main WAL did not recycle"
        );
        let lookup = "SELECT id FROM events WHERE amount=10";
        assert_eq!(read(lookup).unwrap(), [vec![Value::Signed(1)]]);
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
        [vec![Value::Signed(1)]]
    );
    let rows = query(&mut reader, "SELECT data FROM payloads WHERE id=20").unwrap();
    assert!(rows == [vec![payload]]);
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
            [vec![Value::Signed(42)]]);
    }
    assert_eq!(engine.allocate_object_id().unwrap().get(), before.get() + 1);
    query(&mut other, "SET ob_trx_lock_timeout=20000").unwrap();
    let mut emitted = false;
    reader.query(b"SELECT a.id FROM alice a JOIN bob b ON b.id=a.id", None, false, |_, batch, _| {
        if !batch.is_empty() {
            assert_eq!(batch, [vec![Value::Signed(42)]]);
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
    for (sql, expected) in [
        ("SELECT relnamespace FROM pg_class WHERE relname='people' AND relnamespace=2200", &[2200][..]),
        ("SELECT attnum FROM pg_attribute WHERE attrelid=1259 AND attname='relname'", &[2][..]),
        ("SELECT indexrelid FROM pg_index WHERE indrelid=1259 AND indexrelid>2662", &[2663, 3455][..]),
        ("SELECT oid FROM pg_proc WHERE proname='int4eq'", &[65][..]),
    ] {
        let parsed = super::parse(sql.as_bytes(), session.compile_settings()).unwrap();
        let crate::Statement::Select { query: source, .. } =
            parsed.classify().ok().unwrap() else { panic!("expected select") };
        let access = session.read_access().unwrap();
        let plan = super::compile_read(&access, source, crate::catalog::Parameters::Simple).unwrap();
        assert_eq!(plan.explain(|_| b"index").unwrap().access, b"SECONDARY INDEX LOOKUP", "{sql}");
        let mut rows = query(&mut session, sql).unwrap();
        rows.sort_by_key(|row| match row[0] {
            Value::Signed(oid) => oid,
            _ => panic!("expected a catalog integer"),
        });
        assert_eq!(rows, expected.iter().map(|&n| vec![Value::Signed(n)]).collect::<Vec<_>>());
    }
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
        [vec![Value::Signed(2)]]
    );
    assert_eq!(
        run("SELECT b FROM items").unwrap(),
        [vec![Value::Signed(3)]]
    );
    assert_eq!(
        run("SELECT b FROM items WHERE a=2").unwrap(),
        [vec![Value::Signed(3)]]
    );
    run("UPDATE items SET a=4 WHERE id=1").unwrap();
    assert_eq!(
        run("SELECT b FROM items WHERE a=4").unwrap(),
        [vec![Value::Signed(3)]]
    );
    let error = run("SELECT a FROM items WHERE b=3").unwrap_err();
    assert!(
        matches!(error.find::<engine::TabletError>(), Some(engine::TabletError::UnregisteredTablet(id)) if *id == unavailable)
    );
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
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let view = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let edit = database(engine).edit(&transaction, &view);
    // int4pl and int4mi have identical signatures. The catalog selects the operation.
    edit.replace_operator_procedure_for_test(Oid(551), Oid(181)).unwrap();
    // Keep the operator keys unchanged. Make int4 '=' run int4lt and
    // '>=' run int4gt. An equality index probe would lose the matching rows.
    edit.replace_operator_procedure_for_test(Oid(96), Oid(66))
        .unwrap();
    edit.replace_operator_procedure_for_test(Oid(525), Oid(147))
        .unwrap();
    // Swap only int4 < int8 for int4 > int8. A binder widening both
    // operands to int8 would incorrectly keep the ordinary less-than result.
    edit.replace_operator_procedure_for_test(Oid(37), Oid(855))
        .unwrap();
    // NOT IN combines the resolved <> procedure with ALL.
    edit.replace_operator_procedure_for_test(Oid(518), Oid(147))
        .unwrap();
    let mut check = |sql: &str, expected: &[i64]| {
        let rows = query(&mut session, sql).unwrap_or_else(|_| panic!("{sql} failed"));
        assert_eq!(
            rows,
            expected
                .iter()
                .map(|&v| vec![Value::Signed(v)])
                .collect::<Vec<_>>(),
            "{sql}"
        );
    };
    check("SELECT id+1 FROM t ORDER BY id", &[0, 1, 2]);
    check("SELECT id FROM t WHERE id<2147483648 ORDER BY id", &[]);
    check("SELECT id FROM t WHERE id=3", &[1, 2]);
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
    check("SELECT id+1 FROM t ORDER BY id", &[2, 3, 4]);
    check("SELECT id FROM t WHERE id=3 ORDER BY id", &[3]);
}
