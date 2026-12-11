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

//! Local ordered byte keys with repeatable snapshots and serializable writes.
//! Transactions use a private WAL. The instance publishes its SSTable set and
//! recovery point in its own directory, independently of user tablet metadata.

mod cursor;
mod disk;
mod runtime;
mod write;

pub use cursor::Cursor;
use disk::{View, DATASET};
use runtime::Runtime;
use std::fmt;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, RwLock};
use transaction::PhysicalReadLease;
pub use write::Transaction;

pub const PAGE_SIZE: usize = 4096;
pub const MAX_KEY_SIZE: usize = 2 * 1024 * 1024;
pub const MAX_VALUE_SIZE: usize = 16 * 1024 * 1024;
pub type Record = (Vec<u8>, Vec<u8>);

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync {
        path: std::path::PathBuf,
        source: file_io::DirectorySyncError,
    },
    Corrupt(&'static str),
    Busy,
    Conflict,
    Engine(transaction::Error),
    Wal(wal::Error),
    Sstable(sstable::Error),
    Block(storage_io::BlockError),
    KeyTooLarge,
    ValueTooLarge,
    TransactionTooLarge,
    TransactionAborted,
    Poisoned,
    InvalidOptions,
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(output, "KV I/O error: {error}"),
            Self::DirectorySync { path, source } => {
                write!(output, "KV directory sync {}: {source}", path.display())
            }
            Self::Corrupt(message) => write!(output, "corrupt KV storage: {message}"),
            Self::Conflict => output.write_str("concurrent KV transaction conflict"),
            Self::Engine(e) => write!(output, "KV transaction error: {e:?}"),
            Self::Wal(e) => write!(output, "KV WAL error: {e}"),
            Self::Block(e) => write!(output, "KV block error: {e:?}"),
            Self::Sstable(e) => write!(output, "KV SSTable error: {e:?}"),
            Self::Busy => output.write_str("KV storage is already open"),
            Self::KeyTooLarge => output.write_str("KV key exceeds the size limit"),
            Self::ValueTooLarge => output.write_str("KV value exceeds the size limit"),
            Self::TransactionTooLarge => output.write_str("KV transaction exceeds the page limit"),
            Self::TransactionAborted => output.write_str("KV transaction has a failed mutation"),
            Self::Poisoned => output.write_str("KV storage must be reopened after a write failure"),
            Self::InvalidOptions => output.write_str("KV limits must be nonzero"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::DirectorySync { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Maximum mutation bytes per transaction, in 4 KiB units.
    pub max_transaction_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_transaction_pages: 4096,
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub generation: u64,
    /// Foreground SSTable writes. Data-file writes are deferred to maintenance.
    pub pages_written: u64,
    pub bytes_written: u64,
}

impl From<transaction::Error> for Error {
    fn from(error: transaction::Error) -> Self {
        match error {
            transaction::Error::Conflict
            | transaction::Error::StaleWrite
            | transaction::Error::Deadlock => Self::Conflict,
            transaction::Error::Fenced => Self::Poisoned,
            other => Self::Engine(other),
        }
    }
}

impl From<wal::Error> for Error {
    fn from(error: wal::Error) -> Self {
        Self::Wal(error)
    }
}

impl From<storage_io::BlockError> for Error {
    fn from(error: storage_io::BlockError) -> Self {
        Self::Block(error)
    }
}

impl From<sstable::Error> for Error {
    fn from(error: sstable::Error) -> Self {
        Self::Sstable(error)
    }
}

#[derive(Clone)]
pub struct Store {
    runtime: Arc<Runtime>,
    options: Options,
    // Blind writes can publish together. A read-dependent writer validates
    // its predicates and publishes while all other commits are excluded.
    commit_gate: Arc<RwLock<()>>,
}

impl Store {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(
            directory,
            Options::default(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
        )
    }

    pub fn open_existing(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_directory(
            directory.as_ref(),
            Options::default(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
            false,
        )
    }

    pub fn open_with_options(
        directory: impl AsRef<Path>,
        options: Options,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        Self::open_directory(directory.as_ref(), options, durability, summary, true)
    }

    fn open_directory(
        directory: &Path,
        options: Options,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
        create: bool,
    ) -> Result<Self> {
        summary.clear();
        if options.max_transaction_pages == 0 {
            return Err(Error::InvalidOptions);
        }
        Ok(Self {
            runtime: Runtime::open(directory, create, durability, summary)?,
            options,
            commit_gate: Arc::new(RwLock::new(())),
        })
    }

    pub fn check_health(&self) -> Result<()> {
        self.runtime.check_health()
    }

    #[cfg(test)]
    fn maintain(&self) -> Result<()> {
        self.runtime.maintain()
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_health()?;
        Ok(Snapshot {
            snapshot: self.runtime.engine.snapshot(None)?,
            runtime: self.runtime.clone(),
        })
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }

    pub fn begin(&self) -> Result<Transaction<'_>> {
        Transaction::begin(self)
    }
}

#[derive(Clone)]
pub struct Snapshot {
    snapshot: transaction::Snapshot,
    runtime: Arc<Runtime>,
}

impl Snapshot {
    pub fn pin_same_root(&self) -> Result<Self> {
        self.runtime.check_health()?;
        Ok(self.clone())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.runtime.check_health()?;
        let key = encode_key(key)?;
        let (overlay, disk) = self.runtime.pin_snapshot(&self.snapshot)?;
        read_point(&overlay, &disk, self.snapshot.version(), &key)
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        let (overlay, disk) = self.runtime.pin_snapshot(&self.snapshot)?;
        Cursor::new(
            &self.runtime,
            overlay,
            &disk,
            self.snapshot.version(),
            encode_range(range)?,
        )
    }
}

fn read_point(
    overlay: &PhysicalReadLease,
    disk: &View,
    version: u64,
    key: &[u8],
) -> Result<Option<Vec<u8>>> {
    match overlay.read_changes(&[key])?.pop().flatten() {
        Some(change) => Ok(change.value),
        None => disk.get(key, version),
    }
}

// Transaction row keys must be nonempty; one common prefix preserves byte order.
fn encode_key(key: &[u8]) -> Result<Vec<u8>> {
    if key.len() > MAX_KEY_SIZE {
        return Err(Error::KeyTooLarge);
    }
    let mut bytes = Vec::with_capacity(key.len() + 1);
    bytes.push(1);
    bytes.extend_from_slice(key);
    Ok(bytes)
}

fn encode_range(range: Range) -> Result<Range> {
    fn bound(bound: Bound<Vec<u8>>) -> Result<Bound<Vec<u8>>> {
        Ok(match bound {
            Bound::Included(k) => Bound::Included(encode_key(&k)?),
            Bound::Excluded(k) => Bound::Excluded(encode_key(&k)?),
            Bound::Unbounded => Bound::Unbounded,
        })
    }
    Ok(Range {
        start: bound(range.start)?,
        end: bound(range.end)?,
    })
}

#[cfg(test)]
mod tests;
