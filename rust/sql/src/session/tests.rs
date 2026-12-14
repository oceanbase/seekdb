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
use engine::{kv::Store, Error, StorageDirectory};
use kv::KVStore;
use values::ScalarValue;
use std::path::Path;
use std::sync::Arc;
use variables::instance::Config;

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
            KVStore::open(directory.metadata_path())
        } else {
            KVStore::open_existing(directory.metadata_path())
        }
        .map_err(engine::kv::Error::from)?;
        let main = RowStore::open(directory, Store::new(kv.clone()))?;
        Ok(Self { main, kv })
    }
}

fn query(session: &mut Session, sql: &str) -> error::Result<Vec<Vec<ScalarValue>>> {
    let mut rows = Vec::new();
    session.query(sql.as_bytes(), None, false, |_, batch| {
        rows.extend(batch.into_rows());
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
        read("START TRANSACTION").unwrap();
        assert_eq!(
            read("SELECT amount FROM events WHERE id=1").unwrap(),
            [vec![ScalarValue::bigint(10)]]
        );
        write("UPDATE events SET amount=11 WHERE id=1");

        // Only progress on the main WAL proves the reader outlived its redo.
        let insert = b"INSERT INTO payloads VALUES (?, ?)";
        let prepared = writer.describe_prepared(insert).unwrap();
        for id in 1..=20 {
            let values = [ScalarValue::bigint(id), payload.clone()];
            writer
                .query(insert, Some((&prepared, &values)), false, |_, _| Ok(()))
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
    assert!(
        rows == [vec![payload
            .with_type(&types::LogicalType::blob(types::LogicalTypeId::LongBlob).unwrap())
            .unwrap()]]
    );
}

#[test]
fn selected_columns_reach_the_session_as_a_single_borrowable_batch() {
    use values::I64View;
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

    let mut sizes = Vec::new();
    let statement = b"SELECT id,amount*2 AS total,100 AS marker FROM t WHERE enabled=1";
    session
        .query(statement, None, false, |columns, batch| {
            assert_eq!(columns.len(), 3);
            assert_eq!(batch.column_count(), 3);
            for (index, column) in columns.iter().enumerate() {
                assert_eq!(
                    batch.column(index).unwrap().logical_type(),
                    &column.descriptor.logical_type
                );
            }
            sizes.push(batch.row_count());
            if batch.row_count() != 0 {
                let id = batch.column(0).unwrap();
                assert!(matches!(
                    id.i64_view(),
                    Some(I64View::Indexed { indices, .. }) if indices == [0, 2, 3]
                ));
                assert!(matches!(
                    batch.column(2).unwrap().i64_view(),
                    Some(I64View::Constant(Some(100)))
                ));
                let totals = batch.column(1).unwrap();
                assert!(matches!(
                    totals.i64_view(),
                    Some(I64View::Dense { validity: Some(_), .. })
                ));
                let expected = [(1, Some(20)), (3, None), (4, Some(60))];
                for (i, (key, total)) in expected.into_iter().enumerate() {
                    assert_eq!(id.read_i64(i), Ok(Some(key)));
                    assert_eq!(totals.read_i64(i), Ok(total));
                }
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(sizes, [3, 0]);
    let mut calls = 0;
    session
        .query(
            b"SELECT id,amount FROM t WHERE enabled=9",
            None,
            false,
            |columns, batch| {
                assert_eq!(
                    (columns.len(), batch.column_count(), batch.row_count()),
                    (2, 2, 0)
                );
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

    let wal_full = Error::Transaction(TransactionError::Wal(wal::Error::NoSpace(error::resource::DiskFull)));
    let error = crate::into_diagnostic(wal_full.into()).unwrap();
    assert_eq!(error.state, SqlState::DISK_FULL);

    let published = Error::CommitUnknown(Box::new(Error::Io(io::ErrorKind::StorageFull.into())));
    let error = crate::into_diagnostic(published.into()).unwrap();
    assert_eq!(error.state, SqlState::STATEMENT_COMPLETION_UNKNOWN);

    let conflict = || TransactionError::Outcome(TxFailure::StaleWrite);
    let nested = engine::kv::Error::Backend(Box::new(conflict()));
    let metadata: error::Error = Error::from(nested).into();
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

fn datetime_query(sql: &str) -> error::Result<Vec<ScalarValue>> {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    Ok(query(&mut session, sql)?.pop().unwrap())
}

#[test]
fn datetime_cast_and_literal_share_the_pg_epoch() {
    let values = datetime_query("SELECT CAST('2026-12-09 13:45:51.123999' AS DATETIME(3)), TIMESTAMP '2026-12-09 13:45:51.123', CAST('2026-12-09' AS DATETIME)").unwrap();
    for (value, expected) in values.iter().zip([
        850_139_151_124_000,
        850_139_151_123_000,
        850_089_600_000_000,
    ]) {
        assert_eq!(value.as_temporal().unwrap().unwrap().encoded(), expected);
    }
    assert_eq!(values.len(), 3);
    assert_eq!(
        values[0].to_logical_type(),
        types::LogicalType::datetime(3).unwrap()
    );
}

#[test]
fn datetime_null_keeps_its_declared_precision() {
    let values = datetime_query("SELECT CAST(NULL AS DATETIME(3))").unwrap();
    assert_eq!(
        values,
        [ScalarValue::null(types::LogicalType::datetime(3).unwrap())]
    );
}

#[test]
fn invalid_datetime_input_fails_in_binding_or_evaluation() {
    for (sql, state) in [
        (
            "SELECT CAST('0000-00-00' AS DATETIME)",
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW,
        ),
        (
            "SELECT CAST('2026-02-30' AS DATETIME)",
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW,
        ),
        (
            "SELECT TIMESTAMP '2026-02-30 00:00:00'",
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW,
        ),
        (
            "SELECT CAST('oops' AS DATETIME)",
            sql_error::SqlState::INVALID_DATETIME_FORMAT,
        ),
    ] {
        let error = datetime_query(sql).unwrap_err();
        assert_eq!(crate::into_diagnostic(error).unwrap().state, state, "{sql}");
    }
}

#[test]
fn temporal_conversion_observes_selection_short_circuit_and_first_error_order() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql: &str| query(&mut session, sql);
    run("CREATE TABLE dates(id BIGINT PRIMARY KEY, d VARCHAR(20))").unwrap();
    run("INSERT INTO dates VALUES (1, '2000-01-01'), (2, '2026-02-30')").unwrap();
    let rows = run("SELECT CAST(d AS DATETIME) FROM dates WHERE id = 1").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_temporal().unwrap().unwrap().encoded(), 0);
    for sql in [
        "SELECT CASE WHEN id = 2 THEN 0 ELSE CAST(d AS DATETIME) IS NULL END FROM dates",
        "SELECT id = 1 AND CAST(d AS DATETIME) IS NULL FROM dates",
        "SELECT id = 2 OR CAST(d AS DATETIME) IS NULL FROM dates",
    ] {
        assert_eq!(run(sql).unwrap().len(), 2, "{sql}");
    }
    // Row one fails in the second expression. Evaluating entire columns
    // independently would incorrectly report row two's range error first.
    let error = run("SELECT CAST(d AS DATETIME), CAST('oops' AS DATETIME) FROM dates").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::INVALID_DATETIME_FORMAT
    );
}
