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

use crate::runtime::WriterGuard;
use crate::{
    encode_key, encode_range, read_point, CommitInfo, Cursor, Error, Range, Result, Store, DATASET,
    MAX_VALUE_SIZE, PAGE_SIZE,
};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ops::RangeBounds;
use std::sync::Arc;
use transaction::{Isolation, Mutation};

// Checking the set against (begin, commit] also detects inserts into an empty
// scan. Bound the bookkeeping for callers that repeatedly issue distinct reads.
#[derive(Default)]
struct Reads {
    points: BTreeSet<Vec<u8>>,
    ranges: Vec<Range>,
    bytes: usize,
    all: bool,
}

impl Reads {
    fn reserve(&mut self, size: usize) -> bool {
        if self.all {
            return false;
        }
        self.bytes = self.bytes.saturating_add(size + 32);
        if self.bytes <= 256 * 1024 {
            return true;
        }
        self.all = true;
        self.points.clear();
        self.ranges.clear();
        false
    }

    fn point(&mut self, key: &[u8]) {
        if !self.points.contains(key) && self.reserve(key.len()) {
            self.points.insert(key.to_vec());
        }
    }

    fn range(&mut self, range: &Range) {
        let len = |bound: &std::ops::Bound<Vec<u8>>| match bound {
            std::ops::Bound::Included(x) | std::ops::Bound::Excluded(x) => x.len(),
            std::ops::Bound::Unbounded => 0,
        };
        if self.reserve(len(&range.start) + len(&range.end)) {
            self.ranges.push(range.clone());
        }
    }

    fn contains(&self, key: &[u8]) -> bool {
        self.all
            || self.points.contains(key)
            || self.ranges.iter().any(|range| {
                let bounds = (
                    range.start.as_ref().map(Vec::as_slice),
                    range.end.as_ref().map(Vec::as_slice),
                );
                RangeBounds::<[u8]>::contains(&bounds, key)
            })
    }

    fn is_empty(&self) -> bool {
        !self.all && self.points.is_empty() && self.ranges.is_empty()
    }
}

pub struct Transaction<'a> {
    store: &'a Store,
    tx: transaction::Transaction,
    base: transaction::Snapshot,
    view: Arc<crate::disk::View>,
    reads: RefCell<Reads>,
    bytes: usize,
    failed: bool,
    finished: bool,
    // The guard excludes the maintenance recovery cut until decision/abort.
    _writer: WriterGuard<'a>,
}

impl<'a> Transaction<'a> {
    pub(crate) fn begin(store: &'a Store) -> Result<Self> {
        let writer = store.runtime.enter_writer()?;
        let engine = &store.runtime.engine;
        let tx = engine.begin(Isolation::RepeatableRead, false)?;
        let pinned = store
            .runtime
            .pin(Some(&tx))
            .and_then(|(own, _, disk)| Ok((own.committed_at(own.version())?, disk)));
        let (base, view) = match pinned {
            Ok(pins) => pins,
            Err(error) => {
                if engine.abort(&tx).is_err() {
                    store.runtime.fence();
                }
                return Err(error);
            }
        };
        Ok(Self {
            store,
            tx,
            base,
            view,
            _writer: writer,
            reads: Default::default(),
            bytes: 0,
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

    fn overlay(&self) -> Result<transaction::PhysicalReadLease> {
        Ok(self
            .store
            .runtime
            .engine
            .snapshot(Some(&self.tx))?
            .pin_physical(DATASET, self.view.coverage())?)
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.check()?;
        let key = encode_key(key)?;
        self.reads.borrow_mut().point(&key);
        read_point(&self.overlay()?, &self.view, self.base.version(), &key)
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        self.check()?;
        let range = encode_range(range)?;
        self.reads.borrow_mut().range(&range);
        Cursor::new(
            &self.store.runtime,
            self.overlay()?,
            &self.view,
            self.base.version(),
            range,
        )
    }

    fn stage(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let key = encode_key(key)?;
        if value.is_some_and(|v| v.len() > MAX_VALUE_SIZE) {
            return Err(Error::ValueTooLarge);
        }
        let bytes = self
            .bytes
            .saturating_add(key.len() + 32 + value.map_or(0, <[u8]>::len));
        if bytes.div_ceil(PAGE_SIZE) > self.store.options.max_transaction_pages {
            return Err(Error::TransactionTooLarge);
        }
        let mutation = match value {
            Some(v) => Mutation::put(&key, v),
            None => Mutation::delete_storage_key(&key),
        };
        let engine = &self.store.runtime.engine;
        let stmt = engine.begin_statement(&self.tx)?;
        let write = engine.write_statement_batch(&self.tx, &stmt, DATASET, &[mutation]);
        engine.end_statement(&self.tx, &stmt, write.is_err())?;
        write?;
        self.bytes = bytes;
        Ok(())
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.check()?;
        let result = self.stage(key, Some(value));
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

    fn validate_reads(&self) -> Result<()> {
        let latest = self.store.runtime.engine.snapshot(None)?;
        if latest.version() == self.base.version() {
            return Ok(());
        }
        let reads = self.reads.borrow();
        for changed in latest.committed_rows_since(&self.base, DATASET)? {
            if reads.contains(&changed?.key) {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }

    pub fn commit(mut self) -> Result<CommitInfo> {
        self.check()?;
        let engine = &self.store.runtime.engine;
        let result = if self.bytes == 0 {
            engine.commit(&self.tx)
        } else if self.reads.borrow().is_empty() {
            let _blind = self.store.commit_gate.read().map_err(|_| Error::Poisoned)?;
            engine.commit(&self.tx)
        } else {
            let _exclusive = self
                .store
                .commit_gate
                .write()
                .map_err(|_| Error::Poisoned)?;
            self.validate_reads()?;
            engine.commit(&self.tx)
        };
        let generation = match result {
            Ok(version) => version,
            Err(transaction::Error::CommitUnknown | transaction::Error::Fenced) => {
                self.finished = true;
                self.store.runtime.fence();
                return Err(Error::Poisoned);
            }
            Err(error) => return Err(error.into()),
        };
        self.finished = true;
        if self.bytes != 0 {
            self.store.runtime.committed(self.bytes);
        }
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
        if !self.finished && self.store.runtime.engine.abort(&self.tx).is_err() {
            self.store.runtime.fence();
        }
    }
}
