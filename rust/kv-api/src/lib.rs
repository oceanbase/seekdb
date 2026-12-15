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

//! Ordered byte keys, consistent snapshots and atomic write transactions.
//! The caller supplies the backend and controls its lifetime.

use std::{fmt, io, ops::Bound, sync::Arc};

pub const MAX_KEY_SIZE: usize = 2 * 1024 * 1024;
pub const MAX_VALUE_SIZE: usize = 16 * 1024 * 1024;

pub type Record = (Vec<u8>, Vec<u8>);
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corrupt(&'static str),
    Busy,
    Conflict,
    Poisoned,
    TransactionAborted,
    ValueTooLarge,
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Corrupt(why) => write!(f, "corrupt KV data: {why}"),
            Self::Busy => f.write_str("KV store is already open"),
            Self::Conflict => f.write_str("concurrent KV transaction conflict"),
            Self::Poisoned => f.write_str("KV store requires recovery"),
            Self::ValueTooLarge => f.write_str("KV value exceeds the size limit"),
            Self::TransactionAborted => f.write_str("KV transaction was aborted"),
            Self::Backend(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Backend(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Debug)]
pub struct Range {
    pub start: Bound<Vec<u8>>,
    pub end: Bound<Vec<u8>>,
}
impl From<Range> for (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    fn from(range: Range) -> Self {
        (range.start, range.end)
    }
}
impl Default for Range {
    fn default() -> Self {
        Self::all()
    }
}
impl Range {
    pub fn is_empty(&self) -> bool {
        match (&self.start, &self.end) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(a), Bound::Included(b)) => a > b,
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a >= b
            }
        }
    }

    pub fn all() -> Self {
        Self {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }
    pub fn prefix(prefix: &[u8]) -> Self {
        let mut upper = prefix.to_vec();
        let end = loop {
            match upper.pop() {
                Some(255) => (),
                Some(byte) => {
                    upper.push(byte + 1);
                    break Bound::Excluded(upper);
                }
                None => break Bound::Unbounded,
            }
        };
        Self {
            start: Bound::Included(prefix.to_vec()),
            end,
        }
    }
}

pub struct Cursor<'a>(Box<dyn FnMut() -> Option<Result<Record>> + 'a>);
impl<'a> Cursor<'a> {
    pub fn new(next: impl FnMut() -> Option<Result<Record>> + 'a) -> Self {
        Self(Box::new(next))
    }
}
impl Iterator for Cursor<'_> {
    type Item = Result<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        (self.0)()
    }
}

pub trait Read {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn scan(&self, range: Range, with_values: bool) -> Result<Cursor<'_>>;
}
/// Writes commit atomically. Reading a key alone does not reserve it for writing.
pub trait Write {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &[u8]) -> Result<bool>;
    /// Remove a key without requesting its previous existence.
    fn erase(&mut self, key: &[u8]) -> Result<()> {
        self.delete(key).map(drop)
    }
    fn commit(self: Box<Self>) -> Result<()>;
}
pub trait Backend: Send + Sync {
    fn check_health(&self) -> Result<()>;
    fn snapshot(&self) -> Result<Snapshot>;
    fn begin(&self) -> Result<Transaction<'_>>;
}

#[derive(Clone)]
pub struct Store(Arc<dyn Backend>);
impl Store {
    /// Keep a weak reference without extending the lifetime of the backend.
    pub fn downgrade(&self) -> std::sync::Weak<dyn Backend> {
        Arc::downgrade(&self.0)
    }

    pub fn new(backend: impl Backend + 'static) -> Self {
        Self(Arc::new(backend))
    }
    pub fn check_health(&self) -> Result<()> {
        self.0.check_health()
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.0.snapshot()
    }
    pub fn begin(&self) -> Result<Transaction<'_>> {
        self.0.begin()
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }
}

#[derive(Clone)]
pub struct Snapshot(Arc<dyn Read + Send + Sync>);
impl Snapshot {
    pub fn new(reader: impl Read + Send + Sync + 'static) -> Self {
        Self(Arc::new(reader))
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.0.get(key)
    }
    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        self.0.scan(range, true)
    }
    pub fn scan_keys(&self, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        Ok(self.0.scan(range, false)?.map(|row| row.map(|(key, _)| key)))
    }
}

pub struct Transaction<'a>(Box<dyn Write + 'a>);
impl<'a> Transaction<'a> {
    pub fn new(write: impl Write + 'a) -> Self {
        Self(Box::new(write))
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.0.get(key)
    }
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.0.put(key, value)
    }
    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.0.delete(key)
    }
    pub fn erase(&mut self, key: &[u8]) -> Result<()> {
        self.0.erase(key)
    }
    pub fn commit(self) -> Result<()> {
        self.0.commit()
    }
}

/// Ordered reads within a write transaction include earlier writes in that transaction.
pub trait RecordWrite: Write {
    fn first(&self, range: Range) -> Result<Option<Record>>;
}

/// Record mutations require ordered reads in addition to atomic key updates.
pub trait RecordStore: Backend {
    fn begin_records(&self) -> Result<Box<dyn RecordWrite + '_>>;
}
