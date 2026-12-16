// Copyright (c) 2026 OceanBase.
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
use crate::{
    encode_key, encode_range, read_point, CommitInfo, Cursor, Error, KVStore, Range, Result,
    DATASET, MAX_VALUE_SIZE,
};
use engine::{Isolation, Mutation};

pub struct Transaction<'a> {
    store: &'a KVStore,
    tx: engine::Transaction,
    failed: bool,
    finished: bool,
}

impl<'a> Transaction<'a> {
    pub(crate) fn begin(store: &'a KVStore) -> Result<Self> {
        store.check_health()?;
        let tx = store.inner.engine.begin(Isolation::RepeatableRead, false).map_err(Error::transaction)?;
        Ok(Self {
            store,
            tx,
            failed: false,
            finished: false,
        })
    }

    fn check(&self) -> Result<()> {
        if self.failed {
            return Err(Error::TransactionAborted);
        }
        self.store.check_health()
    }

    fn read(&self) -> Result<engine::TabletRead> {
        let snapshot = self.store.inner.engine.snapshot(Some(&self.tx)).map_err(Error::transaction)?;
        self.store.pin(&snapshot)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.check()?;
        let key = encode_key(key)?;
        read_point(&self.read()?, &key)
    }

    pub fn scan_keys(&self, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        self.check()?;
        Cursor::keys(self.store, self.read()?, encode_range(range)?)
    }

    pub fn scan_values(&self, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        Ok(self.scan(range)?.map(|row| row.map(|(_, value)| value)))
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        self.check()?;
        let range = encode_range(range)?;
        Cursor::new(self.store, self.read()?, range)
    }

    fn stage(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let key = encode_key(key)?;
        if value.is_some_and(|v| v.len() > MAX_VALUE_SIZE) {
            return Err(Error::ValueTooLarge);
        }
        let encoded = value.map(crate::encode_value).transpose()?;
        let mutation = match encoded.as_deref() {
            Some(v) => Mutation::put(&key, v),
            None => Mutation::delete_storage_key(&key),
        };
        self.store.inner.engine.write(&self.tx, DATASET, mutation).map_err(Error::tablet)
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.write(key, Some(value))
    }

    pub(crate) fn write(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        self.check()?;
        let result = self.stage(key, value);
        self.failed = result.is_err();
        result
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.check()?;
        let result = self.get(key).and_then(|old| {
            if old.is_none() {
                return Ok(false);
            }
            self.stage(key, None)?;
            Ok(true)
        });
        self.failed = result.is_err();
        result
    }

    pub fn commit(mut self) -> Result<CommitInfo> {
        self.check()?;
        let generation = match self.store.inner.engine.commit(&self.tx) {
            Ok(version) => version,
            Err(engine::Error::CommitUnknown(_) | engine::Error::Transaction(
                engine::TransactionError::Outcome(TxFailure::CommitUnknown) | engine::TransactionError::Fenced,
            )) => {
                self.finished = true;
                self.store.fence();
                return Err(Error::Poisoned);
            }
            Err(error) => return Err(Error::storage(error)),
        };
        self.finished = true;
        Ok(CommitInfo {
            generation,
            pages_written: 0,
            bytes_written: 0,
        })
    }

    pub fn rollback(self) {
        drop(self);
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.finished
            && self.store.inner.engine.abort(&self.tx)
                .is_err()
        {
            self.store.fence();
        }
    }
}
