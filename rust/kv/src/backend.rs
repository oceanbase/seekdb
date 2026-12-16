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

//! Expose the engine-backed store through the common KV interface.

impl From<crate::Error> for kv_api::Error {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Io(error) => Self::Io(error),
            crate::Error::Corrupt(reason) => Self::Corrupt(reason),
            crate::Error::Conflict => Self::Conflict,
            crate::Error::Busy => Self::Busy,
            crate::Error::Poisoned => Self::Poisoned,
            crate::Error::TransactionAborted => Self::TransactionAborted,
            crate::Error::ValueTooLarge => Self::ValueTooLarge,
            other => Self::Backend(Box::new(other)),
        }
    }
}

impl kv_api::Backend for crate::KVStore {
    fn snapshot(&self) -> kv_api::Result<kv_api::Snapshot> {
        Ok(kv_api::Snapshot::new(self.snapshot()?))
    }
    fn begin(&self) -> kv_api::Result<kv_api::Transaction<'_>> {
        Ok(kv_api::Transaction::new(self.begin()?))
    }
    fn check_health(&self) -> kv_api::Result<()> {
        Ok(self.check_health()?)
    }
}

impl kv_api::Read for crate::Snapshot {
    fn get(&self, key: &[u8]) -> kv_api::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn scan(&self, range: kv_api::Range, with_values: bool) -> kv_api::Result<kv_api::Cursor<'_>> {
        if with_values {
            let mut cursor = self.scan(range)?;
            Ok(kv_api::Cursor::new(move || cursor.next().map(|row| row.map_err(Into::into))))
        } else {
            let mut keys = self.scan_keys(range)?;
            Ok(kv_api::Cursor::new(move || keys.next().map(|k| k.map(|k| (k, Vec::new())).map_err(Into::into))))
        }
    }
}

impl kv_api::Write for crate::Transaction<'_> {
    fn get(&self, key: &[u8]) -> kv_api::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn put(&mut self, key: &[u8], value: &[u8]) -> kv_api::Result<()> {
        Ok(self.put(key, value)?)
    }
    fn delete(&mut self, key: &[u8]) -> kv_api::Result<bool> {
        Ok(self.delete(key)?)
    }
    fn erase(&mut self, key: &[u8]) -> kv_api::Result<()> {
        Ok(self.write(key, None)?)
    }
    fn commit(self: Box<Self>) -> kv_api::Result<()> {
        (*self).commit()?;
        Ok(())
    }
}

impl kv_api::RecordStore for crate::KVStore {
    fn begin_records(&self) -> kv_api::Result<Box<dyn kv_api::RecordWrite + '_>> {
        Ok(Box::new(self.begin()?))
    }
}

impl kv_api::RecordWrite for crate::Transaction<'_> {
    fn first(&self, range: kv_api::Range) -> kv_api::Result<Option<kv_api::Record>> {
        Ok(self.scan(range)?.next().transpose()?)
    }
}
