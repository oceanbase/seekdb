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
use row_data::Value;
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

fn query(session: &mut Session, sql: &str) -> error::Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    session.query(sql.as_bytes(), None, false, |_, batch| {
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
    Config::install(&path, Default::default()).unwrap();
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
    Config::install(&path, Default::default()).unwrap();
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
        read("START TRANSACTION").unwrap();
        assert_eq!(
            read("SELECT amount FROM events WHERE id=1").unwrap(),
            [vec![Value::Signed(10)]]
        );
        write("UPDATE events SET amount=11 WHERE id=1");

        // Only progress on the main WAL proves the reader outlived its redo.
        let insert = b"INSERT INTO payloads VALUES (?, ?)";
        let prepared = writer.describe_prepared(insert).unwrap();
        for id in 1..=20 {
            let values = [Value::Signed(id), payload.clone()];
            writer
                .query(insert, Some((&prepared, &values)), false, |_, _| Ok(()))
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
