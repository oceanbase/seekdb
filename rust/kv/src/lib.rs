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

mod backend;
mod cursor;
mod file;
mod write;

pub use cursor::Cursor;
pub use file::FileKV;
use error::transaction::Failure as TxFailure;
use std::fmt;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use engine::METADATA_TABLET as DATASET;
use engine::{SegmentSize, StorageDirectory, StorageEngine, StorageOptions, TabletRead};
pub use write::Transaction;

pub use engine::kv::{Range, Record};
pub const MAX_KEY_SIZE: usize = 2 * 1024 * 1024;
pub const MAX_VALUE_SIZE: usize = 16 * 1024 * 1024;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corrupt(&'static str),
    Busy,
    Conflict,
    Engine(engine::TransactionError),
    Storage(engine::Error),
    Tablet(engine::TabletError),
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
            Self::Engine(e) => write!(output, "KV transaction error: {e}"),
            Self::Storage(error) => write!(output, "KV storage error: {error}"),
            Self::Tablet(error) => write!(output, "KV tablet error: {error}"),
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
            Self::Engine(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Tablet(error) => Some(error),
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

impl From<engine::TransactionError> for Error {
    fn from(error: engine::TransactionError) -> Self {
        match error {
            engine::TransactionError::Outcome(TxFailure::Conflict)
            | engine::TransactionError::Outcome(TxFailure::StaleWrite)
            | engine::TransactionError::Outcome(TxFailure::Deadlock) => Self::Conflict,
            engine::TransactionError::Fenced => Self::Poisoned,
            other => Self::Engine(other),
        }
    }
}

impl From<engine::Error> for Error {
    fn from(error: engine::Error) -> Self {
        match error {
            engine::Error::Io(e) if e.kind() == io::ErrorKind::WouldBlock => Self::Busy,
            engine::Error::Transaction(e) => e.into(),
            engine::Error::Tablet(e) => e.into(),
            other => Self::Storage(other),
        }
    }
}

impl From<engine::TabletError> for Error {
    fn from(error: engine::TabletError) -> Self {
        match error {
            engine::TabletError::Transaction(e) => e.into(),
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
    fenced: AtomicBool,
    _maintenance: engine::MaintenanceWorker,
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
        let directory = StorageDirectory::open(directory, create)?;
        let metadata = FileKV::open_with_durability(
            &directory.metadata_path(),
            directory.can_create_metadata(),
            durability,
            summary,
        )
        .map_err(engine::Error::from)?;
        Self::start(directory, engine::kv::Store::new(metadata), durability, summary)
    }

    /// The caller holds the directory lock while opening the metadata store.
    pub fn open_with_store(directory: StorageDirectory, metadata: engine::kv::Store) -> Result<Self> {
        Self::start(directory, metadata, file_io::DirectoryDurability::Required, &mut Default::default())
    }

    fn start(
        directory: StorageDirectory,
        metadata: engine::kv::Store,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Small,
            table_layout: engine::TableLayout::compact().with_root(DATASET, Some(&LAYOUT)),
            directory_durability: durability,
        };
        let engine = Arc::new(StorageEngine::open_directory(
            directory, options, metadata, summary,
        )?);
        let maintenance = engine.start_maintenance("kv-maintenance", || (engine::DEFAULT_MAINTENANCE_INTERVAL, 2))?;
        Ok(Self {
            inner: Arc::new(Inner {
                engine,
                fenced: AtomicBool::new(false),
                _maintenance: maintenance,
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

    fn pin(&self, snapshot: &engine::Snapshot) -> Result<TabletRead> {
        self.check_health()?;
        Ok(self.inner.engine.read(DATASET, snapshot, None)?)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_health()?;
        Ok(Snapshot {
            snapshot: self.inner.engine.snapshot(None)?,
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

#[derive(Clone)]
pub struct Snapshot {
    snapshot: engine::Snapshot,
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
        physical_type: storage_row::PhysicalType::Bytes,
        byte_constraint: storage_row::ByteConstraint::None,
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
