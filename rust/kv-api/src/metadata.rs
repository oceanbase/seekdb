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

//! Adapt an open KV backend to the tablet metadata protocol.

use std::ops::Bound;
use tablet_metadata::{
    Backend, Cursor, Error, Range, Read, Result, Snapshot, Store, Transaction, Write,
};

fn check_key(key: &[u8]) -> Result<()> {
    if matches!(key.first(), Some(&family) if family <= tablet_metadata::LAST_FAMILY) {
        Ok(())
    } else {
        Err(Error::OutsideMetadata)
    }
}

fn check_range((start, end): &Range) -> Result<()> {
    match start {
        Bound::Included(key) | Bound::Excluded(key) => check_key(key)?,
        Bound::Unbounded => return Err(Error::OutsideMetadata),
    }
    match end {
        // A prefix scan of the final family stops just before the next one.
        Bound::Excluded(key) if key.as_slice() == [tablet_metadata::LAST_FAMILY + 1] => Ok(()),
        Bound::Included(key) | Bound::Excluded(key) => check_key(key),
        Bound::Unbounded => Err(Error::OutsideMetadata),
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Busy => Self::Busy,
            crate::Error::Conflict => Self::Conflict,
            crate::Error::TransactionAborted => Self::TransactionAborted,
            crate::Error::Poisoned => Self::Poisoned,
            other => Self::Backend(Box::new(other)),
        }
    }
}

impl From<crate::Store> for Store {
    fn from(store: crate::Store) -> Self {
        Self::new(store)
    }
}

impl Backend for crate::Store {
    fn check_health(&self) -> Result<()> {
        Ok(self.check_health()?)
    }

    fn snapshot(&self) -> Result<Snapshot> {
        Ok(Snapshot::new(self.snapshot()?))
    }

    fn begin(&self) -> Result<Transaction<'_>> {
        Ok(Box::new(self.begin()?))
    }
}

impl Read for crate::Snapshot {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        check_key(key)?;
        Ok(self.get(key)?)
    }

    fn scan(&self, range: Range, with_values: bool) -> Result<Cursor<'_>> {
        check_range(&range)?;
        let range = crate::Range {
            start: range.0,
            end: range.1,
        };
        let rows = self.0.scan(range, with_values)?;
        Ok(Box::new(rows.map(|r| r.map_err(Error::from))))
    }
}

impl Write for crate::Transaction<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        check_key(key)?;
        Ok(self.get(key)?)
    }
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        check_key(key)?;
        Ok(self.put(key, value)?)
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        check_key(key)?;
        Ok(self.delete(key)?)
    }
    fn erase(&mut self, key: &[u8]) -> Result<()> {
        check_key(key)?;
        Ok(self.erase(key)?)
    }
    fn commit(self: Box<Self>) -> Result<()> {
        Ok((*self).commit()?)
    }
}
