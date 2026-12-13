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

use super::{QueryError, RowStore, Session};
use engine::{kv::Store, Error, StorageDirectory};
use kv::KVStore;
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

#[test]
fn failed_statement_does_not_publish_partial_writes() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let path = dir.path().join("etc/test.conf");
    Config::install(&path, Default::default()).unwrap();
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(instance.main, config, || false, 1);
    let mut run = |sql: &str| {
        let mut rows = Vec::new();
        session.query(sql.as_bytes(), None, false, |_, batch| {
            rows.extend(batch);
            Ok(())
        })?;
        Ok::<_, QueryError>(rows)
    };
    run("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
    run("INSERT INTO t VALUES (1)").unwrap();
    assert!(matches!(
        run("INSERT INTO t VALUES (2), (1)"),
        Err(QueryError::Transaction(
            engine::TransactionError::DuplicateKey { .. }
        ))
    ));
    run("BEGIN").unwrap();
    run("INSERT INTO t VALUES (2)").unwrap();
    run("ROLLBACK").unwrap();
    assert_eq!(
        run("SELECT id FROM t").unwrap(),
        [vec![row_data::Value::Signed(1)]]
    );
}
