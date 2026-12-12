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

//! Expose a shared KV handle to the primary instance as its metadata backend.

use storage_metadata as metadata;

impl crate::KVStore {
    pub fn as_metadata(&self) -> metadata::Store {
        metadata::Store::new(self.clone())
    }
}

impl From<crate::Error> for metadata::Error {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Io(error) => Self::Io(error),
            crate::Error::Corrupt(reason) => Self::Corrupt(reason),
            crate::Error::Conflict => Self::Conflict,
            crate::Error::Busy => Self::Busy,
            crate::Error::Poisoned => Self::Poisoned,
            crate::Error::TransactionAborted => Self::TransactionAborted,
            other => Self::Backend(Box::new(other)),
        }
    }
}

impl metadata::Backend for crate::KVStore {
    fn snapshot(&self) -> metadata::Result<metadata::Snapshot> {
        Ok(metadata::Snapshot::new(self.snapshot()?))
    }
    fn begin(&self) -> metadata::Result<metadata::Transaction<'_>> {
        Ok(metadata::Transaction::new(self.begin()?))
    }
    fn check_health(&self) -> metadata::Result<()> {
        Ok(self.check_health()?)
    }
}

impl metadata::Read for crate::Snapshot {
    fn get(&self, key: &[u8]) -> metadata::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn scan(&self, range: metadata::Range, with_values: bool) -> metadata::Result<metadata::Cursor<'_>> {
        if with_values {
            let mut cursor = self.scan(range)?;
            Ok(metadata::Cursor::new(move || cursor.next().map(|row| row.map_err(Into::into))))
        } else {
            let mut keys = self.scan_keys(range)?;
            Ok(metadata::Cursor::new(move || keys.next().map(|k| k.map(|k| (k, Vec::new())).map_err(Into::into))))
        }
    }
}

impl metadata::Write for crate::Transaction<'_> {
    fn get(&self, key: &[u8]) -> metadata::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn put(&mut self, key: &[u8], value: &[u8]) -> metadata::Result<()> {
        Ok(self.put(key, value)?)
    }
    fn delete(&mut self, key: &[u8]) -> metadata::Result<bool> {
        Ok(self.delete(key)?)
    }
    fn commit(self: Box<Self>) -> metadata::Result<()> {
        (*self).commit()?;
        Ok(())
    }
}
