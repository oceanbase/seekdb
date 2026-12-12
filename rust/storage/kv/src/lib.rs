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

//! Local ordered byte keys with repeatable-read transactions.
//! Transactions use a private WAL. The instance publishes its SSTable set and
//! recovery point in its own directory, independently of user tablet metadata.

mod cursor;
mod metadata;
mod write;

pub use cursor::Cursor;
use std::fmt;
use std::io;
use std::ops::Bound;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use storage_engine::METADATA_TABLET as DATASET;
use storage_engine::{SegmentSize, StorageDirectory, StorageEngine, StorageOptions};
use tablet_storage::TabletRead;
pub use write::Transaction;

pub use storage_metadata::Range;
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
    Engine(transaction::Error),
    Storage(storage_engine::Error),
    Tablet(tablet_storage::Error),
    KeyTooLarge,
    ValueTooLarge,
    TransactionAborted,
    Poisoned,
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(output, "KV I/O error: {error}"),
            Self::Corrupt(message) => write!(output, "corrupt KV storage: {message}"),
            Self::Conflict => output.write_str("concurrent KV transaction conflict"),
            Self::Engine(e) => write!(output, "KV transaction error: {e:?}"),
            Self::Storage(error) => write!(output, "KV storage error: {error:?}"),
            Self::Tablet(error) => write!(output, "KV tablet error: {error:?}"),
            Self::Busy => output.write_str("KV storage is already open"),
            Self::KeyTooLarge => output.write_str("KV key exceeds the size limit"),
            Self::ValueTooLarge => output.write_str("KV value exceeds the size limit"),
            Self::TransactionAborted => output.write_str("KV transaction has a failed mutation"),
            Self::Poisoned => output.write_str("KV storage must be reopened after a write failure"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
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

impl From<storage_engine::Error> for Error {
    fn from(error: storage_engine::Error) -> Self {
        match error {
            storage_engine::Error::Io(e) if e.kind() == io::ErrorKind::WouldBlock => Self::Busy,
            storage_engine::Error::Transaction(e) => e.into(),
            storage_engine::Error::Tablet(e) => e.into(),
            other => Self::Storage(other),
        }
    }
}

impl From<tablet_storage::Error> for Error {
    fn from(error: tablet_storage::Error) -> Self {
        match error {
            tablet_storage::Error::Transaction(e) => e.into(),
            other => Self::Tablet(other),
        }
    }
}

#[derive(Clone)]
pub struct KVStore {
    inner: Arc<Inner>,
}

struct Inner {
    engine: Arc<StorageEngine>,
    fenced: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl KVStore {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_durability(
            directory,
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
        )
    }

    pub fn open_existing(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_directory(
            directory.as_ref(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
            false,
        )
    }

    pub fn open_with_durability(
        directory: impl AsRef<Path>,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        Self::open_directory(directory.as_ref(), durability, summary, true)
    }

    fn open_directory(
        directory: &Path,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
        create: bool,
    ) -> Result<Self> {
        summary.clear();
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Small,
            table_layout: tablet_storage::TableLayout::compact().with_root(DATASET, Some(&LAYOUT)),
            directory_durability: durability,
        };
        let directory = StorageDirectory::open(directory, create)?;
        let metadata = storage_metadata::Store::open_with_durability(
            &directory.metadata_path(),
            directory.can_create_metadata(),
            durability,
            summary,
        )
        .map_err(storage_engine::Error::from)?;
        let engine = Arc::new(StorageEngine::open_directory(
            directory, options, metadata, summary,
        )?);
        let fenced = Arc::new(AtomicBool::new(false));
        let (stop, receiver) = mpsc::channel();
        let worker_engine = Arc::clone(&engine);
        let worker_fenced = Arc::clone(&fenced);
        let worker = thread::Builder::new()
            .name("kv-maintenance".into())
            .spawn(move || {
                while receiver.recv_timeout(Duration::from_secs(10))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    match catch_unwind(AssertUnwindSafe(|| {
                        maintain(&worker_engine, &worker_fenced)
                    })) {
                        Ok(Ok(())) => continue,
                        Ok(Err(error)) => eprintln!("KV maintenance failed: {error}"),
                        Err(_) => {}
                    }
                    worker_fenced.store(true, Ordering::Release);
                    break;
                }
            })?;
        Ok(Self {
            inner: Arc::new(Inner {
                engine,
                fenced,
                stop,
                worker: Some(worker),
            }),
        })
    }

    pub fn check_health(&self) -> Result<()> {
        if self.inner.fenced.load(Ordering::Acquire) {
            Err(Error::Poisoned)
        } else {
            Ok(())
        }
    }

    fn fence(&self) {
        self.inner.fenced.store(true, Ordering::Release);
    }

    fn pin(&self, snapshot: &transaction::Snapshot) -> Result<TabletRead> {
        self.check_health()?;
        Ok(self.inner.engine.tablets().pin_read(DATASET, snapshot)?)
    }

    #[cfg(test)]
    fn maintain(&self) -> Result<()> {
        maintain(&self.inner.engine, &self.inner.fenced)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_health()?;
        Ok(Snapshot {
            snapshot: self.inner.engine.transaction_engine().snapshot(None)?,
            kv: self.clone(),
        })
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }

    pub fn begin(&self) -> Result<Transaction<'_>> {
        Transaction::begin(self)
    }
}

fn maintain(engine: &StorageEngine, fenced: &AtomicBool) -> Result<()> {
    if fenced.load(Ordering::Acquire) {
        return Err(Error::Poisoned);
    }
    let floor = engine.transaction_engine().snapshot(None)?.version();
    if let Err(error) = engine.maintain(floor) {
        fenced.store(true, Ordering::Release);
        return Err(error.into());
    }
    Ok(())
}

#[derive(Clone)]
pub struct Snapshot {
    snapshot: transaction::Snapshot,
    kv: KVStore,
}

impl Snapshot {
    pub fn pin_same_root(&self) -> Result<Self> {
        self.kv.check_health()?;
        Ok(self.clone())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.kv.check_health()?;
        let key = encode_key(key)?;
        read_point(&self.kv.pin(&self.snapshot)?, &key)
    }

    pub fn scan_keys(&self, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        Cursor::keys(&self.kv, self.kv.pin(&self.snapshot)?, encode_range(range)?)
    }

    pub fn scan_values(&self, range: Range) -> Result<impl Iterator<Item = Result<Vec<u8>>> + '_> {
        Ok(self.scan(range)?.map(|row| row.map(|(_, value)| value)))
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        Cursor::new(
            &self.kv,
            self.kv.pin(&self.snapshot)?,
            encode_range(range)?,
        )
    }
}

// The key travels separately in ordered form. The single value column is
// non-nullable, so an empty byte string remains distinct from a missing key.
static LAYOUT: std::sync::LazyLock<storage_row::Layout> = std::sync::LazyLock::new(|| {
    let column = |id| storage_row::Column {
        id,
        kind: storage_row::Kind::Bytes,
        nullable: false,
        added: 0,
        dropped: None,
        missing: None,
    };
    storage_row::Layout::new(0, vec![column(1), column(2)]).unwrap()
});

fn encode_value(value: &[u8]) -> Result<Vec<u8>> {
    let capacity = storage_row::IMAGE_HEADER_BYTES + storage_row::field_size(Some(value));
    let mut row = storage_row::Encoder::with_capacity(capacity);
    row.push(LAYOUT.columns()[1].id, Some(value)).ok_or(Error::ValueTooLarge)?;
    row.finish_image(LAYOUT.generation()).ok_or(Error::ValueTooLarge)
}

fn decode_value(row: &[u8]) -> Result<Vec<u8>> {
    let mut value = None;
    LAYOUT.visit(row, storage_row::Selection::All, |_, bytes| {
        value = bytes;
        Some(())
    }).ok_or(Error::Corrupt("invalid value row"))?;
    Ok(value.ok_or(Error::Corrupt("missing value"))?.to_vec())
}

fn read_point(read: &TabletRead, key: &[u8]) -> Result<Option<Vec<u8>>> {
    read
        .get_many(&[key])?
        .pop()
        .flatten()
        .map(|row| decode_value(&row.value))
        .transpose()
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
