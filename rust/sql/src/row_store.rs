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

use std::ops::Bound::{Included, Unbounded};
use std::sync::Arc;

use types::{ColumnDesc, RowLayout};
use values::{Row, ScalarValue};
use types::LogicalType;
use engine::{
    DirectoryDurability, SegmentSize, StorageDirectory, StorageEngine, StorageOptions,
    TabletRead, TabletScan,
};
use engine::{ScanRange, Snapshot, TabletId};

mod mutations;
mod table;

use table::key;
pub use table::Table;

#[derive(Debug)]
pub enum Error {
    Unsupported,
    InvalidRow,
    RowTooLarge,
    Tablet(engine::TabletError),
    Transaction(engine::TransactionError),
    RowConflict(Option<engine::LockRelease>),
}

impl From<engine::TabletError> for Error {
    fn from(error: engine::TabletError) -> Self {
        match error {
            engine::TabletError::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(error),
        }
    }
}

/// Shared handle for user tables and their indexes.
#[derive(Clone)]
pub struct RowStore(Arc<StorageEngine>);

impl RowStore {
    pub fn open(
        directory: StorageDirectory,
        metadata: engine::kv::Store,
    ) -> Result<Self, engine::Error> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Standard,
            table_layout: engine::TableLayout::default().with_root(engine::METADATA_TABLET, None),
            directory_durability: DirectoryDurability::Required,
        };
        let engine =
            StorageEngine::open_directory(directory, options, metadata, &mut Default::default())?;
        Ok(Self(Arc::new(engine)))
    }

    pub fn engine(&self) -> &Arc<StorageEngine> {
        &self.0
    }

    pub(crate) fn pin(&self, snapshot: &Snapshot, table: &Table) -> Result<PinnedTable, Error> {
        self.pin_selected(snapshot, table, None)
    }

    pub(crate) fn pin_selected(&self, snapshot: &Snapshot, table: &Table, slots: Option<&[usize]>) -> Result<PinnedTable, Error> {
        let primary = if let Some(slots) = slots.filter(|slots| !table.reads_all_values(slots)) {
            let ids = slots.iter().map(|&slot| {
                u32::try_from(table.columns().get(slot).ok_or(Error::InvalidRow)?.id).map_err(|_| Error::InvalidRow)
            }).collect::<Result<Vec<_>, _>>()?;
            self.0.read(table.tablet, snapshot, Some(&ids))?
        } else {
            self.0.read(table.tablet, snapshot, None)?
        };
        let indexes = table
            .indexes
            .iter()
            .map(|index| {
                let tablet = index.tablet;
                self.0.read(tablet, snapshot, None)
                    .map(|read| (tablet, read))
                    .map_err(Error::from)
            })
            .collect::<Result<_, _>>()?;
        Ok(PinnedTable {
            table: table.clone(),
            primary,
            indexes,
        })
    }
}

pub struct PinnedTable {
    table: Table,
    primary: TabletRead,
    indexes: Vec<(TabletId, TabletRead)>,
}

impl PinnedTable {
    pub fn table(&self) -> &Table {
        &self.table
    }

    pub fn scan(&self, first: Option<i64>, last: Option<i64>) -> Result<RowCursor<'_>, Error> {
        let first = first.map(key);
        let last = last.map(key);
        let lower = first
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let upper = last
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let rows = self.primary.scan(ScanRange {
            lower,
            upper,
            reverse: false,
            limit: usize::MAX,
        })?;
        Ok(RowCursor {
            table: &self.table,
            rows,
            index_key: None,
            columns: self.primary.columns(),
        })
    }

    pub fn lookup(&self, index: TabletId, value: i64) -> Result<RowCursor<'_>, Error> {
        let (_, index) = self
            .indexes
            .iter()
            .find(|(id, _)| *id == index)
            .ok_or(Error::InvalidRow)?;
        let mut upper = [u8::MAX; 16];
        let prefix = key(value);
        upper[..8].copy_from_slice(&prefix);
        let rows = index.scan(ScanRange {
            lower: Included(&prefix),
            upper: Included(&upper),
            reverse: false,
            limit: usize::MAX,
        })?;
        Ok(RowCursor {
            table: &self.table,
            rows,
            index_key: Some(value),
            columns: None,
        })
    }
}

static INDEX_LAYOUT: std::sync::LazyLock<RowLayout> = std::sync::LazyLock::new(|| {
    RowLayout::new(vec![
        ColumnDesc {
            logical_type: LogicalType::I64,
            nullable: false,
        };
        2
    ])
});

pub struct RowCursor<'a> {
    table: &'a Table,
    rows: TabletScan,
    index_key: Option<i64>,
    columns: Option<&'a [u32]>,
}

impl<'a> RowCursor<'a> {
    pub(super) fn advance_into(
        &mut self,
        output: &mut values::ColumnarBatchWriter,
        row_index: usize,
    ) -> Result<bool, Error> {
        if self.index_key.is_some() {
            return Err(Error::InvalidRow);
        }
        let Some((key, row)) = self.rows.next().transpose()? else {
            return Ok(false);
        };
        self.table
            .decode_into(&key, &row.value, self.columns, output, row_index)?;
        Ok(true)
    }

    pub fn advance(&mut self) -> Result<Option<Row>, Error> {
        let Some((key, row)) = self.rows.next().transpose()? else {
            return Ok(None);
        };
        if let Some(secondary) = self.index_key {
            let primary = u64::from_be_bytes(
                row.value
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::InvalidRow)?,
            );
            return Row::new(
                &INDEX_LAYOUT,
                vec![
                    ScalarValue::bigint(secondary),
                    ScalarValue::bigint((primary ^ (1 << 63)) as i64),
                ],
            )
            .map(Some)
            .map_err(|_| Error::InvalidRow);
        }
        self.table.decode(&key, &row.value, self.columns).map(Some)
    }
}
