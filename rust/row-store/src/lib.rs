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

use engine::TabletId;
use engine::{DirectoryDurability, SegmentSize, StorageDirectory, StorageEngine, StorageOptions};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexEncoding {
    Signed,
    BigEndianPrefix,
    NamePrefix,
    PackedColumn,
}

/// The base write and every maintained index for a single physical leaf.
pub struct LeafStorage {
    pub base: engine::WriteTarget,
    pub indexes: Vec<IndexTarget>,
    pub codec: RowCodec,
}

pub struct IndexTarget {
    pub tablet: TabletId,
    pub column: u64,
    pub encoding: IndexEncoding,
    pub unique: bool,
}

mod codec;
mod mutations;
mod scan;

pub use mutations::RowWriter;
pub use scan::{lookup, RowCursor};

pub use codec::{key, RowCodec};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unsupported row operation")]
    Unsupported,
    #[error("column does not exist")]
    UnknownColumn,
    #[error("invalid row value")]
    InvalidRow,
    #[error("numeric value out of range")]
    NumericOverflow,
    #[error("null value violates not-null constraint")]
    NotNullViolation,
    #[error("row exceeds the storage size limit")]
    RowTooLarge,
    #[error("null value in non-nullable column")]
    NotNull { slot: usize },
    #[error("duplicate key")]
    DuplicateKey { tablet: TabletId },
    #[error("row storage failed: {0}")]
    Engine(error::Error),
}

impl From<engine::TabletError> for Error {
    fn from(error: engine::TabletError) -> Self {
        Self::Engine(error.into())
    }
}

pub fn open(
    directory: StorageDirectory,
    metadata: engine::kv::Store,
) -> Result<StorageEngine, engine::Error> {
    let options = StorageOptions {
        wal_segment_size: SegmentSize::Standard,
        table_layout: engine::TableLayout::default().with_root(engine::METADATA_TABLET, None),
        directory_durability: DirectoryDurability::Required,
    };
    StorageEngine::open_directory(directory, options, metadata, &mut Default::default())
}
