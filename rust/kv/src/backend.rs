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

impl From<crate::Error> for engine::kv::Error {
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

impl engine::kv::Backend for crate::KVStore {
    fn snapshot(&self) -> engine::kv::Result<engine::kv::Snapshot> {
        Ok(engine::kv::Snapshot::new(self.snapshot()?))
    }
    fn begin(&self) -> engine::kv::Result<engine::kv::Transaction<'_>> {
        Ok(engine::kv::Transaction::new(self.begin()?))
    }
    fn check_health(&self) -> engine::kv::Result<()> {
        Ok(self.check_health()?)
    }
}

impl engine::kv::Read for crate::Snapshot {
    fn get(&self, key: &[u8]) -> engine::kv::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn scan(&self, range: engine::kv::Range, with_values: bool) -> engine::kv::Result<engine::kv::Cursor<'_>> {
        if with_values {
            let mut cursor = self.scan(range)?;
            Ok(engine::kv::Cursor::new(move || cursor.next().map(|row| row.map_err(Into::into))))
        } else {
            let mut keys = self.scan_keys(range)?;
            Ok(engine::kv::Cursor::new(move || keys.next().map(|k| k.map(|k| (k, Vec::new())).map_err(Into::into))))
        }
    }
}

impl engine::kv::Write for crate::Transaction<'_> {
    fn get(&self, key: &[u8]) -> engine::kv::Result<Option<Vec<u8>>> {
        Ok(self.get(key)?)
    }
    fn put(&mut self, key: &[u8], value: &[u8]) -> engine::kv::Result<()> {
        Ok(self.put(key, value)?)
    }
    fn delete(&mut self, key: &[u8]) -> engine::kv::Result<bool> {
        Ok(self.delete(key)?)
    }
    fn erase(&mut self, key: &[u8]) -> engine::kv::Result<()> {
        Ok(self.write(key, None)?)
    }
    fn commit(self: Box<Self>) -> engine::kv::Result<()> {
        (*self).commit()?;
        Ok(())
    }
}
