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

//! Snapshot reads and atomic publication of tablet metadata.
//! The instance supplies an open backend. The engine never opens or owns its files.

use std::{
    fmt,
    ops::Bound,
    sync::{Arc, Weak},
};

pub type Result<T> = std::result::Result<T, Error>;
pub type Record = (Vec<u8>, Vec<u8>);
pub type Cursor<'a> = Box<dyn Iterator<Item = Result<Record>> + 'a>;

/// Keep definite failures distinct from errors with an uncertain commit outcome.
#[derive(Debug)]
pub enum Error {
    Busy,
    Conflict,
    TransactionAborted,
    Poisoned,
    OutsideMetadata,
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("KV store is already open"),
            Self::Conflict => f.write_str("concurrent KV transaction conflict"),
            Self::TransactionAborted => f.write_str("KV transaction was aborted"),
            Self::Poisoned => f.write_str("KV store requires recovery"),
            Self::OutsideMetadata => f.write_str("key outside the tablet metadata namespace"),
            Self::Backend(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Tablet metadata occupies the binary key families from Root through Decision.
/// Keys in the same backend belonging to other components must stay inaccessible.
pub const LAST_FAMILY: u8 = 21;
pub type Range = (Bound<Vec<u8>>, Bound<Vec<u8>>);

pub trait Read: Send + Sync {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn scan(&self, range: Range, with_values: bool) -> Result<Cursor<'_>>;
}

pub trait Write {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &[u8]) -> Result<bool>;
    fn erase(&mut self, key: &[u8]) -> Result<()>;
    fn commit(self: Box<Self>) -> Result<()>;
}

pub trait Backend: Send + Sync {
    fn check_health(&self) -> Result<()>;
    fn snapshot(&self) -> Result<Snapshot>;
    fn begin(&self) -> Result<Transaction<'_>>;
}

pub type Transaction<'a> = Box<dyn Write + 'a>;

#[derive(Clone)]
pub struct Store(Arc<dyn Backend>);

impl Store {
    pub fn new(backend: impl Backend + 'static) -> Self {
        Self(Arc::new(backend))
    }
    pub fn downgrade(&self) -> Weak<dyn Backend> {
        Arc::downgrade(&self.0)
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
}

#[derive(Clone)]
pub struct Snapshot(Arc<dyn Read>);
impl Snapshot {
    pub fn new(reader: impl Read + 'static) -> Self {
        Self(Arc::new(reader))
    }
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.0.get(key)
    }
    pub fn scan(&self, range: impl Into<Range>) -> Result<Cursor<'_>> {
        self.0.scan(range.into(), true)
    }
    pub fn scan_keys(
        &self,
        range: impl Into<Range>,
    ) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        Ok(self
            .0
            .scan(range.into(), false)?
            .map(|row| row.map(|(key, _)| key)))
    }
}
