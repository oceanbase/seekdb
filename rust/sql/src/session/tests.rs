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

pub(super) fn query(session: &mut Session, sql: &str) -> Result<Vec<Vec<ScalarValue>>, error::Error> {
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
        [vec![ScalarValue::bigint(1)]]
    );
}

#[test]
fn index_snapshot_survives_main_wal_recycling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("etc/test.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let payload = ScalarValue::binary([0, 0xff].repeat(512 * 1024).into());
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
            [vec![ScalarValue::bigint(10)]]
        );
        write("UPDATE events SET amount=11 WHERE id=1");

        // Only progress on the main WAL proves the reader outlived its redo.
        let insert = b"INSERT INTO payloads VALUES (?, ?)";
        let prepared = writer.describe_prepared(insert, &[]).unwrap();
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
    query(&mut other, "SET ob_trx_lock_timeout=20000").unwrap();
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
        let plan = super::compile_read(&access, source, crate::catalog::Parameters::Simple)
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
    let original = session.describe_prepared(b"SELECT id FROM labels", &[]).unwrap();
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
    run("UPDATE items SET a=4 WHERE id=1").unwrap();
    assert_eq!(
        run("SELECT b FROM items WHERE a=4").unwrap(),
        [vec![ScalarValue::integer(3)]]
    );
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
        let plan = super::compile_read(&access, source, crate::catalog::Parameters::Simple)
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
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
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
        let metadata = session.describe_prepared(sql.as_bytes(), &[]).unwrap();
        assert_eq!(metadata.columns[0].descriptor.sql_type.oid(), expected);
        let rows = query(&mut session, sql).unwrap();
        assert_eq!(rows[0][0].is_null(), sql.contains("NULL"));
    }
    let invalid = query(&mut session, "SELECT CAST('2026-02-30' AS DATE)").unwrap_err();
    assert_eq!(crate::into_diagnostic(invalid).unwrap().state, sql_error::SqlState::DATETIME_FIELD_OVERFLOW);
    for sql in [
        "SELECT TIME '12:34:56'",
        "SELECT CAST(NULL AS DATETIME(3))",
        "SELECT CAST('oops' AS DATETIME)",
        "SELECT CAST('00:00:00' AS TIME) LIMIT 0",
    ] {
        let error = query(&mut session, sql).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(error).unwrap().state,
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "{sql}"
        );
    }
    let metadata = session.describe_prepared(b"SELECT $1::timestamp", &[]).unwrap();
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
    let metadata = session.describe_prepared(sql, &[]).unwrap();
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
fn sql_functions_execute_while_unsupported_procedures_only_parse() {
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

    for source in [
        "CREATE PROCEDURE p() BEGIN INSERT INTO sample VALUES (1); END",
        "CALL p()",
    ] {
        crate::parse_statement(source.as_bytes(), crate::StackBounds { low: 0, high: usize::MAX }, Default::default())
            .unwrap_or_else(|_| panic!("failed to parse {source}"));
        let error = crate::into_diagnostic(query(&mut session, source).unwrap_err()).unwrap();
        assert_eq!(error.state, sql_error::SqlState::FEATURE_NOT_SUPPORTED, "{source}");
    }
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
    let prepared = session.describe_prepared(sql, &[]).unwrap();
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
    let prepared = session.describe_prepared(sql, &[]).unwrap();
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
    let prepared = first.describe_prepared(sql, &[]).unwrap();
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
    let description = first.describe_prepared(insert, &[]).unwrap();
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
    let prepared = first.describe_prepared(write, &[]).unwrap();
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
        let metadata = waiter.describe_prepared(insert, &[]).unwrap();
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
fn cancellation_and_timeouts_discard_staged_settings() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use variables::{Key, Value};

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
    session.settings.assign(Key::QueryTimeout, Some(Value::Integer(1)), false, false);
    let error = query(&mut session, select).unwrap_err();
    assert_eq!(error.downcast_ref::<executor::ReadInterruption>(), Some(&executor::ReadInterruption::TimedOut));
    session.settings.assign(Key::QueryTimeout, Some(Value::Integer(10_000_000)), false, false);
    assert_eq!(query(&mut session, "SELECT current_setting('application_name')").unwrap(),
        [vec![crate::system_view::text("reader")]]);
}

fn wait_for_conflict<T>(instance: &Instance, task: &std::thread::JoinHandle<T>) -> bool {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(10);
    while !task.is_finished() && Instant::now() < deadline {
        if instance.main.engine().client_is_blocked_by(2, &[1]) {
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
fn role_rename_keeps_the_original_oid_across_name_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut admin = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut peer = Session::new(instance.main, config, || false, 2);
    query(&mut admin, "CREATE ROLE first_name").unwrap();
    query(&mut admin, "CREATE TABLE owned(i int)").unwrap();
    query(&mut admin, "ALTER TABLE owned OWNER TO first_name").unwrap();
    let initial = query(&mut admin, "SELECT oid FROM pg_roles WHERE rolname='first_name'").unwrap();
    query(&mut peer, "SET SESSION AUTHORIZATION first_name").unwrap();

    query(&mut admin, "BEGIN").unwrap();
    query(&mut admin, "ALTER USER first_name RENAME TO second_name").unwrap();
    assert_eq!(query(&mut admin, "SELECT oid FROM pg_roles WHERE rolname='second_name'").unwrap(), initial);
    assert_eq!(query(&mut peer, "SELECT oid FROM pg_roles WHERE rolname='first_name'").unwrap(), initial);
    query(&mut admin, "ROLLBACK").unwrap();
    assert_eq!(query(&mut admin, "SELECT oid FROM pg_roles WHERE rolname='first_name'").unwrap(), initial);

    query(&mut admin, "ALTER ROLE first_name RENAME TO second_name").unwrap();
    query(&mut admin, "CREATE ROLE first_name").unwrap();
    assert_ne!(query(&mut admin, "SELECT oid FROM pg_roles WHERE rolname='first_name'").unwrap(), initial);
    assert_eq!(query(&mut admin, "SELECT relowner FROM pg_class WHERE relname='owned'").unwrap(), initial);
    assert_eq!(query(&mut peer, "SELECT current_user, session_user").unwrap(),
        query(&mut admin, "SELECT 'second_name'::name, 'second_name'::name").unwrap());
}

#[test]
fn drop_role_distinguishes_current_and_session_identity() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut client = Session::new(instance.main, config, || false, 1);
    for sql in ["CREATE ROLE login_role SUPERUSER", "CREATE ROLE active_role SUPERUSER",
        "SET SESSION AUTHORIZATION login_role", "SET ROLE active_role"] {
        query(&mut client, sql).unwrap();
    }
    for (sql, message) in [("DROP USER active_role", "current user cannot be dropped"),
        ("DROP ROLE login_role", "session user cannot be dropped")] {
        let error = crate::into_diagnostic(query(&mut client, sql).unwrap_err()).unwrap();
        assert_eq!(error.state, sql_error::SqlState::OBJECT_IN_USE);
        assert_eq!(error.message, message);
    }
}

fn concurrent_role_rename(finish: &str, reuse: bool) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    for sql in ["CREATE ROLE old_name", "CREATE TABLE payload(i int)", "ALTER TABLE payload OWNER TO old_name"] {
        query(&mut holder, sql).unwrap();
    }
    let source = "SELECT oid FROM pg_roles WHERE rolname='old_name'";
    let original = query(&mut holder, source).unwrap();
    query(&mut holder, "BEGIN").unwrap();
    query(&mut holder, "ALTER ROLE old_name RENAME TO held").unwrap();
    let job = std::thread::spawn(move || {
        query(&mut waiter, "SET lock_timeout='10s'").unwrap();
        query(&mut waiter, "ALTER USER old_name RENAME TO wanted")
    });
    assert!(wait_for_conflict(&instance, &job));
    let replacement = reuse.then(|| {
        query(&mut holder, "CREATE ROLE old_name").unwrap();
        let oid = query(&mut holder, source).unwrap();
        assert_ne!(oid, original);
        oid
    });
    query(&mut holder, finish).unwrap();
    let result = job.join().unwrap();
    if finish == "ROLLBACK" {
        result.unwrap();
        assert_eq!(query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='wanted'").unwrap(), original);
    } else {
        let diag = crate::into_diagnostic(result.unwrap_err()).unwrap();
        assert_eq!(diag.state, sql_error::SqlState::INTERNAL_ERROR);
        assert_eq!(diag.message, "tuple concurrently updated");
        assert_eq!(query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='held'").unwrap(), original);
        assert!(query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='wanted'").unwrap().is_empty());
    }
    assert_eq!(query(&mut holder, source).unwrap(), replacement.unwrap_or_default());
    assert_eq!(query(&mut holder, "SELECT relowner FROM pg_class WHERE relname='payload'").unwrap(), original);
    assert_eq!(query(&mut holder, "SELECT refobjid FROM pg_shdepend WHERE objid='payload'::regclass
        AND classid=1259 AND refclassid=1260 AND deptype='o'").unwrap(), original);
}

#[test]
fn waiting_role_rename_reports_committed_update() {
    concurrent_role_rename("COMMIT", false);
}

#[test]
fn waiting_role_rename_succeeds_after_rollback() {
    concurrent_role_rename("ROLLBACK", false);
}

#[test]
fn waiting_role_rename_leaves_same_name_replacement_alone() {
    concurrent_role_rename("COMMIT", true);
}

#[test]
fn unrelated_role_writes_commit_while_a_rename_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut peer = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE alpha", "CREATE ROLE beta", "BEGIN", "ALTER ROLE alpha RENAME TO pending"] {
        query(&mut holder, sql).unwrap();
    }
    for sql in ["SET lock_timeout='1s'", "BEGIN", "ALTER ROLE beta RENAME TO done",
        "ALTER ROLE done LOGIN", "COMMIT"] {
        query(&mut peer, sql).unwrap();
    }
    query(&mut holder, "ROLLBACK").unwrap();
    assert_eq!(query(&mut peer, "SELECT count(*) FROM pg_roles WHERE rolname='alpha' OR (rolname='done' AND rolcanlogin)").unwrap(),
        query(&mut peer, "SELECT 2::bigint").unwrap());
}

#[test]
fn drop_special_roles_checks_privileges_then_each_target() {
    use sql_error::SqlState;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut client = Session::new(instance.main, config, || false, 1);
    query(&mut client, "CREATE ROLE ordinary").unwrap();
    query(&mut client, "SET ROLE ordinary").unwrap();
    for (sql, state) in [("DROP ROLE CURRENT_USER", SqlState::INSUFFICIENT_PRIVILEGE),
        ("DROP USER IF EXISTS none", SqlState::RESERVED_NAME)] {
        assert_eq!(crate::into_diagnostic(query(&mut client, sql).unwrap_err()).unwrap().state, state);
    }
    query(&mut client, "RESET ROLE").unwrap();
    for (sql, state) in [("DROP ROLE missing, SESSION_USER", SqlState::UNDEFINED_OBJECT),
        ("DROP ROLE ordinary, PUBLIC", SqlState::INVALID_PARAMETER_VALUE)] {
        assert_eq!(crate::into_diagnostic(query(&mut client, sql).unwrap_err()).unwrap().state, state);
    }
    query(&mut client, "DROP ROLE ordinary").unwrap();
}

#[test]
fn repeatable_read_identity_follows_the_oid_while_role_scan_keeps_its_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut writer = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut reader = Session::new(instance.main, config, || false, 2);
    query(&mut writer, "CREATE ROLE first_login").unwrap();
    for sql in ["SET ROLE first_login", "SET default_transaction_isolation='repeatable read'", "BEGIN"] {
        query(&mut reader, sql).unwrap();
    }
    let scan = "SELECT rolname FROM pg_roles WHERE rolname='first_login'";
    let before = query(&mut reader, scan).unwrap();
    assert_eq!(before.len(), 1);
    query(&mut writer, "ALTER ROLE first_login RENAME TO next_login").unwrap();
    assert_eq!(query(&mut reader, scan).unwrap(), before);
    let observed = query(&mut reader,
        "SELECT current_user='next_login',pg_get_userbyid(oid)='next_login' FROM pg_roles WHERE rolname='first_login'").unwrap();
    assert_eq!(observed, query(&mut reader, "SELECT true,true").unwrap());
}

#[test]
fn drop_waiting_on_rename_does_not_block_independent_role_grants() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config.clone(), || false, 2);
    let mut peer = Session::new(instance.main.clone(), config, || false, 3);
    for sql in ["CREATE ROLE original", "CREATE ROLE grp", "CREATE ROLE mem", "BEGIN",
        "ALTER ROLE original RENAME TO retained", "CREATE ROLE original"] {
        query(&mut holder, sql).unwrap();
    }
    let identities = "SELECT oid, rolname FROM pg_roles WHERE rolname IN ('original','retained') ORDER BY oid";
    let expected = query(&mut holder, identities).unwrap();
    assert_eq!(expected.len(), 2);
    let job = std::thread::spawn(move || {
        query(&mut waiter, "SET lock_timeout='10s'").unwrap();
        query(&mut waiter, "DROP ROLE original")
    });
    assert!(wait_for_conflict(&instance, &job));
    query(&mut peer, "SET lock_timeout='2s'").unwrap();
    query(&mut peer, "GRANT grp TO mem").unwrap();
    query(&mut holder, "COMMIT").unwrap();
    let diag = crate::into_diagnostic(job.join().unwrap().unwrap_err()).unwrap();
    assert_eq!(diag.state, sql_error::SqlState::INTERNAL_ERROR);
    assert_eq!(query(&mut peer, identities).unwrap(), expected);
}

#[test]
fn repeatable_read_rename_rechecks_a_transient_unique_key() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    for sql in ["CREATE ROLE first_role", "CREATE ROLE second_role", "BEGIN",
        "ALTER ROLE first_role RENAME TO transient", "ALTER ROLE transient RENAME TO first_role"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut waiter, "SET lock_timeout='10s'").unwrap();
    query(&mut waiter, "SET default_transaction_isolation='repeatable read'").unwrap();
    query(&mut waiter, "BEGIN").unwrap();
    let expected = query(&mut waiter, "SELECT oid FROM pg_roles WHERE rolname='second_role'").unwrap();
    let job = std::thread::spawn(move || {
        query(&mut waiter, "ALTER ROLE second_role RENAME TO transient")?;
        query(&mut waiter, "COMMIT")
    });
    assert!(wait_for_conflict(&instance, &job));
    query(&mut holder, "COMMIT").unwrap();
    job.join().unwrap().unwrap();
    assert_eq!(query(&mut holder, "SELECT oid FROM pg_roles WHERE rolname='transient'").unwrap(), expected);
}

// Drive the same wait edge as the two-session pgtest schedules. The caller
// supplies the holder's final statements and checks the resulting identities or dependencies.
fn concurrent_role_change(
    setup: &[&str],
    statement: &'static str,
    finish: &[&str],
    check: impl FnOnce(&mut Session, Result<Vec<Vec<ScalarValue>>, error::Error>),
) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    query(&mut holder, "SET lock_timeout='3s'").unwrap();
    query(&mut waiter, "SET lock_timeout='10s'").unwrap();
    for sql in setup {
        query(&mut holder, sql).unwrap();
    }
    let job = std::thread::spawn(move || query(&mut waiter, statement));
    assert!(wait_for_conflict(&instance, &job), "{statement}");
    for sql in finish {
        query(&mut holder, sql).unwrap();
    }
    check(&mut holder, job.join().unwrap());
}

#[test]
fn drop_role_binds_later_names_after_waiting() {
    concurrent_role_change(
        &["CREATE ROLE a", "CREATE ROLE b", "CREATE TABLE dep(i int)", "BEGIN",
          "ALTER TABLE dep OWNER TO a", "ALTER TABLE dep OWNER TO root"],
        "DROP ROLE a,b",
        &["ALTER ROLE b RENAME TO retained", "COMMIT"],
        |session, result| {
            let diag = crate::into_diagnostic(result.unwrap_err()).unwrap();
            assert_eq!(diag.state, sql_error::SqlState::UNDEFINED_OBJECT);
            assert_eq!(query(session, "SELECT count(*) FROM pg_roles WHERE rolname IN ('a','retained')").unwrap(),
                query(session, "SELECT 2::bigint").unwrap());
        },
    );
}

#[test]
fn drop_role_refetches_later_tuples_by_selected_oid() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config.clone(), || false, 2);
    let mut peer = Session::new(instance.main.clone(), config, || false, 3);
    for sql in ["CREATE ROLE a", "CREATE ROLE b", "BEGIN", "ALTER ROLE a LOGIN"] {
        query(&mut holder, sql).unwrap();
    }
    let job = std::thread::spawn(move || query(&mut waiter, "DROP ROLE a,b"));
    assert!(wait_for_conflict(&instance, &job));
    query(&mut peer, "SET lock_timeout='3s'").unwrap();
    query(&mut peer, "ALTER ROLE b RENAME TO retained").unwrap();
    query(&mut peer, "CREATE ROLE b").unwrap();
    let replacement = query(&mut peer, "SELECT oid FROM pg_roles WHERE rolname='b'").unwrap();
    assert_eq!(replacement.len(), 1);
    query(&mut holder, "ROLLBACK").unwrap();
    job.join().unwrap().unwrap();
    assert_eq!(query(&mut peer, "SELECT oid FROM pg_roles WHERE rolname IN ('a','b','retained')").unwrap(),
        replacement);
}

#[test]
fn drop_role_sees_revoke_and_owner_transfer_after_commit() {
    concurrent_role_change(
        &["CREATE ROLE grp", "CREATE ROLE mem", "GRANT grp TO mem", "CREATE TABLE dep(i int)",
          "ALTER TABLE dep OWNER TO grp", "BEGIN", "REVOKE grp FROM mem"],
        "DROP ROLE grp",
        &["ALTER TABLE dep OWNER TO root", "COMMIT"],
        |session, result| {
            result.unwrap();
            assert!(query(session, "SELECT oid FROM pg_roles WHERE rolname='grp'").unwrap().is_empty());
            assert_eq!(query(session, "SELECT relowner='root'::regrole FROM pg_class WHERE relname='dep'").unwrap(),
                query(session, "SELECT true").unwrap());
        },
    );
}

#[test]
fn drop_role_rolls_back_prior_deletes_on_dependency_failure() {
    concurrent_role_change(
        &["CREATE ROLE grp", "CREATE ROLE mem", "GRANT grp TO mem", "CREATE TABLE dep(i int)",
          "ALTER TABLE dep OWNER TO mem", "BEGIN", "ALTER ROLE grp LOGIN"],
        "DROP ROLE grp,mem",
        &["ROLLBACK"],
        |session, result| {
            let diag = crate::into_diagnostic(result.unwrap_err()).unwrap();
            assert_eq!(diag.state, sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
            assert_eq!(query(session, "SELECT pg_has_role('mem','grp','MEMBER')").unwrap(),
                query(session, "SELECT true").unwrap());
        },
    );
}

#[test]
fn waiting_grant_leaves_unrelated_ddl_and_grants_free() {
    concurrent_role_change(
        &["CREATE ROLE a", "CREATE ROLE b", "CREATE ROLE c", "CREATE ROLE d", "BEGIN", "DROP ROLE a"],
        "GRANT a TO b",
        &["GRANT c TO d", "CREATE TABLE unrelated(i int)", "ROLLBACK"],
        |session, result| {
            result.unwrap();
            assert_eq!(query(session, "SELECT pg_has_role('b','a','MEMBER'),pg_has_role('d','c','MEMBER')").unwrap(),
                query(session, "SELECT true,false").unwrap());
        },
    );
}

#[test]
fn concurrent_grants_cannot_close_a_membership_cycle() {
    for (setup, grant) in [
        (&["CREATE ROLE a", "CREATE ROLE b", "BEGIN", "GRANT a TO b"][..], "GRANT b TO a"),
        (&["CREATE ROLE a", "CREATE ROLE b", "CREATE ROLE c", "CREATE ROLE d",
           "GRANT b TO c", "GRANT d TO a", "BEGIN", "GRANT a TO b"][..], "GRANT c TO d"),
    ] {
        concurrent_role_change(setup, grant, &["COMMIT"], |session, result| {
            let diag = crate::into_diagnostic(result.unwrap_err()).unwrap();
            assert_eq!(diag.state, sql_error::SqlState::INVALID_GRANT_OPERATION);
            assert_eq!(query(session, "SELECT pg_has_role('b','a','MEMBER'),pg_has_role('a','b','MEMBER')").unwrap(),
                query(session, "SELECT true,false").unwrap());
        });
    }
}

#[test]
fn grant_resolves_later_targets_without_inheriting_the_old_owners_rights() {
    concurrent_role_change(
        &["CREATE ROLE first_r", "CREATE ROLE later_r", "CREATE ROLE mem", "CREATE ROLE holder_r",
          "CREATE TABLE audit_data(i int)", "ALTER TABLE audit_data OWNER TO later_r",
          "BEGIN", "GRANT first_r TO holder_r"],
        "GRANT first_r,later_r TO mem",
        &["ALTER ROLE later_r RENAME TO retained", "CREATE ROLE later_r", "COMMIT"],
        |session, result| {
            result.unwrap();
            let status = query(session, "SELECT pg_has_role('mem','later_r','MEMBER'),
                pg_has_role('mem','retained','MEMBER'),has_table_privilege('mem','audit_data','SELECT')").unwrap();
            assert_eq!(status, query(session, "SELECT true,false,false").unwrap());
        },
    );
}

#[test]
fn revoke_missing_later_target_restores_the_first_membership() {
    concurrent_role_change(
        &["CREATE ROLE first_r", "CREATE ROLE later_r", "CREATE ROLE mem", "CREATE ROLE holder_r",
          "GRANT first_r,later_r TO mem", "BEGIN", "GRANT first_r TO holder_r"],
        "REVOKE first_r,later_r FROM mem",
        &["ALTER ROLE later_r RENAME TO retained", "COMMIT"],
        |session, result| {
            let diag = crate::into_diagnostic(result.unwrap_err()).unwrap();
            assert_eq!(diag.state, sql_error::SqlState::UNDEFINED_OBJECT);
            let status = query(session, "SELECT pg_has_role('mem','first_r','MEMBER'),
                pg_has_role('mem','retained','MEMBER')").unwrap();
            assert_eq!(status, query(session, "SELECT true,true").unwrap());
        },
    );
}

#[test]
fn drop_role_rescans_memberships_after_waiting_for_child_delete() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config.clone(), || false, 2);
    let mut peer = Session::new(instance.main.clone(), config, || false, 3);
    for sql in ["CREATE ROLE grp", "CREATE ROLE memb", "CREATE ROLE child", "GRANT grp TO memb",
        "GRANT memb TO child", "BEGIN", "DROP ROLE child"] {
        query(&mut holder, sql).unwrap();
    }
    let job = std::thread::spawn(move || query(&mut waiter, "DROP ROLE memb"));
    assert!(wait_for_conflict(&instance, &job));
    query(&mut peer, "SET lock_timeout='3s'").unwrap();
    query(&mut peer, "REVOKE grp FROM memb").unwrap();
    query(&mut holder, "ROLLBACK").unwrap();
    job.join().unwrap().unwrap();
    assert!(query(&mut peer, "SELECT oid FROM pg_roles WHERE rolname='memb'").unwrap().is_empty());
    assert_eq!(query(&mut peer, "SELECT pg_has_role('child','grp','MEMBER')").unwrap(),
        query(&mut peer, "SELECT false").unwrap());
}

#[test]
fn grant_options_and_initial_members_do_not_lock_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut peer = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE grp", "CREATE ROLE mem", "CREATE ROLE leaf_user", "GRANT grp TO mem",
        "GRANT mem TO leaf_user"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut peer, "SET lock_timeout='2s'").unwrap();
    for sql in ["GRANT grp TO mem", "GRANT grp TO mem WITH ADMIN OPTION", "CREATE ROLE new_group ROLE mem"] {
        query(&mut holder, "BEGIN").unwrap();
        query(&mut holder, sql).unwrap();
        query(&mut peer, "BEGIN").unwrap();
        query(&mut peer, "DROP ROLE leaf_user").unwrap();
        assert!(query(&mut peer, "SELECT oid FROM pg_roles WHERE rolname='leaf_user'").unwrap().is_empty());
        query(&mut peer, "ROLLBACK").unwrap();
        query(&mut holder, "ROLLBACK").unwrap();
    }
}

#[test]
fn role_settings_do_not_block_owner_transfer_or_hide_a_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut peer = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE cfg", "CREATE ROLE victim", "CREATE TABLE dep(i int)",
        "BEGIN", "ALTER ROLE cfg SET statement_timeout='4s'"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut peer, "SET lock_timeout='2s'").unwrap();
    query(&mut peer, "ALTER TABLE dep OWNER TO victim").unwrap();
    let err = query(&mut holder, "DROP ROLE victim").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    query(&mut holder, "ROLLBACK").unwrap();
    assert_eq!(query(&mut peer, "SELECT relowner='victim'::regrole FROM pg_class WHERE relname='dep'").unwrap(),
        query(&mut peer, "SELECT true").unwrap());
}

#[test]
fn waiting_grant_uses_authority_checked_before_the_target_lock() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut waiter = Session::new(instance.main.clone(), config, || false, 2);
    for sql in ["CREATE ROLE grp", "CREATE ROLE manager", "CREATE ROLE mem",
        "GRANT grp TO manager WITH ADMIN OPTION", "BEGIN", "REVOKE ADMIN OPTION FOR grp FROM manager"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut waiter, "SET ROLE manager").unwrap();
    let job = std::thread::spawn(move || query(&mut waiter, "GRANT grp TO mem"));
    assert!(wait_for_conflict(&instance, &job));
    query(&mut holder, "COMMIT").unwrap();
    job.join().unwrap().unwrap();
    assert_eq!(query(&mut holder, "SELECT pg_has_role('mem','grp','MEMBER')").unwrap(),
        query(&mut holder, "SELECT true").unwrap());
}

#[test]
fn creating_a_table_keeps_committed_default_grants_during_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut holder = Session::new(instance.main.clone(), config.clone(), || false, 1);
    let mut peer = Session::new(instance.main, config, || false, 2);
    for sql in ["CREATE ROLE victim", "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO victim",
        "BEGIN", "ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM victim"] {
        query(&mut holder, sql).unwrap();
    }
    query(&mut peer, "SET lock_timeout='2s'").unwrap();
    query(&mut peer, "CREATE TABLE during_revoke(i int)").unwrap();
    query(&mut holder, "COMMIT").unwrap();
    query(&mut peer, "CREATE TABLE after_revoke(i int)").unwrap();
    let access = query(&mut peer, "SELECT has_table_privilege('victim','during_revoke','SELECT'),
        has_table_privilege('victim','after_revoke','SELECT')").unwrap();
    assert_eq!(access, query(&mut peer, "SELECT true,false").unwrap());
    let err = query(&mut holder, "DROP ROLE victim").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
}

#[test]
fn role_guard_retry_keeps_earlier_memberships_atomic() {
    for (first, second) in [("m", "g"), ("g", "m")] {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let cfg = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
        let mut holder = Session::new(instance.main.clone(), cfg.clone(), || false, 1);
        let mut waiter = Session::new(instance.main.clone(), cfg.clone(), || false, 2);
        let mut peer = Session::new(instance.main.clone(), cfg, || false, 3);
        for role in [first, second, "x", "y", "earlier"] {
            query(&mut holder, &format!("CREATE ROLE {role}")).unwrap();
        }
        for sql in ["GRANT earlier TO m", "GRANT g TO m,y", "BEGIN", "REVOKE g FROM m"] {
            query(&mut holder, sql).unwrap();
        }
        for sql in ["SET lock_timeout='4s'", "BEGIN", "GRANT m TO x"] {
            query(&mut peer, sql).unwrap();
        }
        let job = std::thread::spawn(move || query(&mut waiter, "GRANT earlier,g TO m WITH ADMIN OPTION"));
        assert!(wait_for_conflict(&instance, &job));
        query(&mut holder, "COMMIT").unwrap();
        let start = std::time::Instant::now();
        while !instance.main.engine().client_is_blocked_by(2, &[3]) {
            assert!(!job.is_finished() && start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::yield_now();
        }
        query(&mut peer, "REVOKE g FROM y").unwrap();
        query(&mut peer, "COMMIT").unwrap();
        job.join().unwrap().unwrap();
        let roles = query(&mut holder, "SELECT pg_has_role('m','earlier','MEMBER'),
            pg_has_role('x','g','MEMBER'),pg_has_role('y','g','MEMBER')").unwrap();
        assert_eq!(roles, query(&mut holder, "SELECT true,true,false").unwrap());
    }
}

#[test]
fn drop_owned_waits_for_its_table_without_blocking_unrelated_acl_changes() {
    concurrent_role_change(
        &["CREATE ROLE owner_r", "CREATE ROLE cfg", "CREATE TABLE dep(i int)",
          "ALTER TABLE dep OWNER TO owner_r", "BEGIN", "LOCK TABLE dep IN ACCESS EXCLUSIVE MODE"],
        "DROP OWNED BY owner_r",
        &["ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO cfg",
          "GRANT CREATE ON DATABASE test TO cfg", "ROLLBACK"],
        |session, result| {
            result.unwrap();
            assert!(query(session, "SELECT oid FROM pg_class WHERE relname='dep'").unwrap().is_empty());
        },
    );
}

#[test]
fn default_acl_writers_change_independent_owners() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let cfg = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut a = Session::new(instance.main.clone(), cfg.clone(), || false, 1);
    let mut b = Session::new(instance.main, cfg, || false, 2);
    for sql in ["CREATE ROLE template_owner", "CREATE ROLE recipient", "BEGIN",
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO recipient"] {
        query(&mut a, sql).unwrap();
    }
    query(&mut b, "SET lock_timeout='3s'").unwrap();
    query(&mut b, "ALTER DEFAULT PRIVILEGES FOR ROLE template_owner GRANT SELECT ON TABLES TO recipient").unwrap();
    query(&mut a, "ROLLBACK").unwrap();
    assert_eq!(query(&mut b, "SELECT defaclrole='template_owner'::regrole FROM pg_default_acl").unwrap(),
        query(&mut b, "SELECT true").unwrap());
}
