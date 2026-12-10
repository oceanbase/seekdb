// Copyright (c) 2025 OceanBase.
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

use std::ops::{
    Bound::{Included, Unbounded},
    RangeInclusive,
};

use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};
use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex};
use executor::{
    AnnReader, CandidateLookup, Cursor, IndexReader, PartitionReader, PartitionedReader, ReadTypes,
    ScanBounds, ScanReader, StatementWriter,
};
use physical_plan::AnnSearch;
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_engine::{ColumnDefault, Partitioning, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType};
use tablet_storage::{TabletRead, TabletScan};
use transaction::{ScanRange, Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use engine_runtime::{IndexKeys, IndexKind, Instance, PinnedRows, RowWrite, RowWriteTarget};

mod fulltext;
mod fulltext_read;
mod keys;

use keys::{PrimaryKey, RowKey, key};
pub(crate) mod index_metadata;

pub(crate) use fulltext::Backfill as FulltextBackfill;
pub(crate) use fulltext::{refresh_statistics as refresh_fulltext_statistics, STATISTICS_KEY as FULLTEXT_STATISTICS_KEY};

pub(crate) struct TableLayout {
    layout: RowLayout,
    primary: PrimaryKey,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
}

impl TableLayout {
    pub(crate) fn document_column(&self) -> Option<u64> {
        self.primary.document_slot().map(|slot| self.columns[slot].id)
    }
}

#[derive(Clone)]
pub(crate) struct Table {
    name: Vec<u8>,
    tablet: TabletId,
    write_targets: Vec<RowWriteTarget>,
    base_tablets: Vec<TabletId>,
    partition: Option<Partitioning>,
    selected_leaves: Option<Vec<usize>>,
    revision: i64,
    indexes: Vec<engine_runtime::Index>,
    primary: PrimaryKey,
    document_mapping: Option<TabletId>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
}

impl Table {
    pub(crate) fn from_catalog(table: engine_runtime::Table) -> Result<Self, QueryError> {
        let parsed = sql_engine::parse_statement(
            &table.definition,
            sql_engine::StackBounds { low: 0, high: usize::MAX },
            Default::default(),
        ).map_err(|_| QueryError::Unsupported)?;
        let sql_engine::Statement::Ddl {
            command: sql_engine::DdlStatement::CreateTable(create),
            ..
        } = parsed
            .classify::<()>()
            .map_err(|_| QueryError::InvalidRow)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let columns = create
            .bind_storage_columns::<()>(true)
            .map_err(|_| QueryError::InvalidRow)?;
        let partition = create.bind_partition::<()>(&columns).map_err(|_| QueryError::InvalidRow)?;
        if partition.as_ref().map_or(1, Partitioning::count) != table.partition_count() {
            return Err(QueryError::InvalidRow);
        }
        let base_tablets = table.base_tablets().collect::<Vec<_>>();
        let write_targets = (0..base_tablets.len()).map(|ordinal| {
            table.partition_write_target(ordinal).ok_or(QueryError::InvalidRow)
        }).collect::<Result<_, _>>()?;
        let storage = Self::layout_for(columns)?;
        let document_mapping = table.indexes.iter().find(|index| index.kind == IndexKind::DocumentMapping);
        if document_mapping.map(|index| index.column) != storage.document_column() {
            return Err(QueryError::InvalidRow);
        }
        let document_mapping = document_mapping.map(|index| index.tablet);
        let TableLayout { layout, primary, columns, defaults } = storage;
        Ok(Self {
            name: create.target.name.to_vec(),
            tablet: table.tablet,
            write_targets,
            base_tablets,
            partition,
            selected_leaves: None,
            revision: i64::try_from(table.revision.get()).map_err(|_| QueryError::InvalidRow)?,
            primary,
            document_mapping,
            layout,
            columns,
            defaults,
            indexes: table.indexes,
        })
    }

    pub(crate) fn name(&self) -> &[u8] {
        &self.name
    }

    pub(crate) fn index_name(&self, tablet: &TabletId) -> &[u8] {
        self.indexes.iter().find(|index| index.tablet == *tablet)
            .map_or(b"", |index| index.name.as_slice())
    }

    pub(crate) fn visible_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|column| column.visibility == ColumnVisibility::Visible)
    }

    pub(crate) fn partition_count(&self) -> usize {
        self.base_tablets.len()
    }

    fn leaf_selected(&self, ordinal: usize) -> bool {
        self.selected_leaves.as_ref().is_none_or(|selected| selected.binary_search(&ordinal).is_ok())
    }

    pub(crate) fn identity(&self) -> (TabletId, u64) {
        (self.tablet, self.revision as u64)
    }

    pub(crate) fn max_primary_key(&self) -> Option<u64> {
        match self.layout.column(self.primary.integer_slot()?)?.ty {
            SqlType::Integer(IntegerType::Signed(width)) => Some(width.unsigned_max() >> 1),
            _ => None,
        }
    }

    pub(crate) fn layout_for(
        columns: Vec<ColumnDefinition>,
    ) -> Result<TableLayout, QueryError> {
        let primary = PrimaryKey::bind(&columns)?;
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        for (slot, c) in columns.into_iter().enumerate() {
            let hidden_id = primary.generated_slot() == Some(slot)
                && !c.visible && c.data_type == ColumnKind::Varbinary && c.size == 16;
            if c.generated
                || (!c.visible && !hidden_id)
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.current_default_is_expression
            {
                return Err(QueryError::Unsupported);
            }
            let text_collation = || c.text_collation.map(sql_types::TextCollation::catalog_id).ok_or(QueryError::InvalidRow);
            let (scalar, collation, chars) = match c.data_type {
                ColumnKind::Signed(width) => {
                    (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
                }
                ColumnKind::Varchar => (ScalarType::Varchar, text_collation()?, true),
                ColumnKind::Char => (ScalarType::Character, text_collation()?, true),
                ColumnKind::Varbinary => (ScalarType::Varchar, 63, false),
                ColumnKind::Text(kind) => (lob_scalar(kind), text_collation()?, false),
                ColumnKind::Blob(kind) => (lob_scalar(kind), 63, false),
                _ => return Err(QueryError::Unsupported),
            };
            let nullable = c.nullable && !hidden_id && !primary.columns().contains(&slot);
            let ty = ColumnType {
                scalar,
                nullable,
                precision: c.storage.precision,
                scale: c.storage.scale,
                length: i32::try_from(c.size).map_err(|_| QueryError::Unsupported)?,
                length_in_characters: chars,
                collation,
            };
            let sql_type = ty
                .sql_type(CollationCoercibility::Implicit)
                .ok_or(QueryError::Unsupported)?;
            typed.push(ColumnDesc { ty: sql_type, nullable });
            let default = if c.storage.has_current_default {
                let raw = &c.storage.current_default;
                let value = match sql_type {
                    SqlType::Integer(kind) => match decode_integer(kind, raw) {
                        Ok(IntegerDefault::Signed(value)) => Value::Signed(value),
                        _ => return Err(QueryError::Unsupported),
                    },
                    SqlType::Varchar(ty) | SqlType::Char(ty) if std::str::from_utf8(raw).is_ok() => {
                        Value::Text(raw.as_slice().into(), ty.text)
                    }
                    _ => return Err(QueryError::Unsupported),
                };
                Some(value)
            } else {
                None
            };
            defaults.push(default);
            metadata.push(Column {
                id: c.storage.id,
                name: c.name,
                visibility: if hidden_id { ColumnVisibility::Hidden } else { ColumnVisibility::Visible },
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            });
        }
        Ok(TableLayout {
            layout: RowLayout::new(typed),
            primary,
            columns: metadata,
            defaults,
        })
    }

    pub(crate) fn write_target(&self) -> transaction::WriteTarget {
        self.write_targets[0].write_target()
    }

    pub(crate) fn index_column(&self, name: &[u8]) -> Result<u64, QueryError> {
        if matches!(self.primary, PrimaryKey::Heap(_)) {
            return Err(QueryError::Unsupported);
        }
        for (slot, column) in self.columns.iter().enumerate() {
            if !self.primary.columns().contains(&slot)
                && catalog_metadata::name_matches(false, &column.name, name)
                && matches!(
                    self.layout.column(slot).map(|column| column.ty),
                    Some(SqlType::Integer(IntegerType::Signed(_)))
                )
            {
                return Ok(column.id);
            }
        }
        Err(QueryError::Unsupported)
    }

    fn fulltext_indexes(&self) -> Vec<FulltextIndex> {
        self.indexes.iter()
            .filter(|index| matches!(index.kind, IndexKind::Fulltext { .. }))
            .map(|index| FulltextIndex {
                id: index.tablet.0,
                version: self.revision,
                name: index.name.clone(),
                columns: index.columns().collect(),
            })
            .collect()
    }

    pub(crate) fn fulltext_index_column(&self, name: &[u8]) -> Result<u64, QueryError> {
        self.columns.iter().enumerate().find_map(|(slot, column)| {
            (column.visibility == ColumnVisibility::Visible
                && catalog_metadata::name_matches(false, &column.name, name)
                && self.layout.column(slot).and_then(|column| fulltext::text_type(column.ty)).is_some())
                .then_some(column.id)
        }).ok_or(QueryError::Unsupported)
    }

    pub(crate) fn backfill_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, engine_runtime::Error> {
        let row = self
            .decode(row)
            .map_err(|_| engine_runtime::Error::InvalidCatalog)?;
        self.index_key(column, unique, primary, row.values())
            .map_err(|_| engine_runtime::Error::InvalidCatalog)
    }

    fn index_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[Value],
    ) -> Result<Option<Vec<u8>>, QueryError> {
        let slot = self
            .columns
            .iter()
            .position(|item| item.id == column)
            .ok_or(QueryError::InvalidRow)?;
        match row.get(slot) {
            Some(Value::Null) => Ok(None),
            Some(Value::Binary(id)) if self.primary.document_slot() == Some(slot) => Ok(Some(id.to_vec())),
            Some(Value::Signed(value)) => {
                let mut encoded = Vec::with_capacity(16);
                encoded.extend_from_slice(&key(*value));
                if !unique {
                    encoded.extend_from_slice(primary);
                }
                Ok(Some(encoded))
            }
            _ => Err(QueryError::InvalidRow),
        }
    }

    fn metadata(&self, view_columns: Option<&[Vec<u8>]>) -> Result<catalog_metadata::Table, QueryError> {
        // The binder sees the view's projection. Scan slots and write defaults use the base layout.
        let columns = match view_columns {
            Some(names) => names.iter().map(|name| {
                let mut column = self.visible_columns()
                    .find(|column| catalog_metadata::name_matches(false, &column.name, name))
                    .cloned()
                    .ok_or(QueryError::InvalidView)?;
                column.name.clone_from(name);
                Ok(column)
            }).collect::<Result<_, QueryError>>()?,
            None => self.columns.clone(),
        };
        Ok(catalog_metadata::Table {
            id: self.tablet.0,
            version: self.revision,
            has_triggers: false,
            columns,
        })
    }

    fn partition_of(&self, row: &[Value]) -> Result<usize, QueryError> {
        let Some(partition) = &self.partition else { return Ok(0) };
        partition.locate(row)?.ok_or(QueryError::NoPartition)
    }

    fn partition_of_document(&self, document: ::fulltext::ranker::DocId) -> Result<usize, QueryError> {
        fulltext::document_partition(document, self.partition_count())
    }

    fn primary_key(&self, row: &[Value]) -> Result<RowKey, QueryError> {
        self.primary.encode(row, &self.layout)
    }

    fn posting_suffix<'a>(&self, row: &'a [Value], primary: &'a [u8]) -> Result<&'a [u8], QueryError> {
        let Some(slot) = self.primary.document_slot() else { return Ok(primary) };
        match row.get(slot) {
            Some(Value::Binary(id)) if id.len() == 16 => Ok(id),
            _ => Err(QueryError::InvalidRow),
        }
    }

    fn encode(&self, values: &[Value]) -> Result<Vec<u8>, QueryError> {
        let mut encoded = Vec::new();
        for (slot, value) in values.iter().enumerate() {
            let column = self.layout.column(slot).ok_or(QueryError::InvalidRow)?;
            if matches!(value, Value::Null) && column.nullable {
                encoded.push(0);
                continue;
            }
            encoded.push(1);
            match (column.ty, value) {
                (SqlType::Integer(IntegerType::Signed(width)), Value::Signed(value))
                    if (*value << (64 - width as u32)) >> (64 - width as u32) == *value =>
                {
                    encoded.extend_from_slice(&value.to_le_bytes());
                }
                (SqlType::Varchar(ty) | SqlType::Char(ty), Value::Text(value, _)) => {
                    let text = std::str::from_utf8(value).map_err(|_| QueryError::InvalidRow)?;
                    if text.chars().count() > ty.max_chars as usize {
                        return Err(QueryError::InvalidRow);
                    }
                    let stored = if matches!(column.ty, SqlType::Char(_)) {
                        text.trim_end_matches(' ')
                    } else {
                        text
                    };
                    append_bytes(&mut encoded, stored.as_bytes())?;
                }
                (SqlType::Text(ty), Value::Text(value, _))
                    if value.len() <= ty.kind.max_bytes() as usize
                        && std::str::from_utf8(value).is_ok() =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Blob(kind), Value::Binary(value))
                    if value.len() <= kind.max_bytes() as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Varbinary(ty), Value::Binary(value))
                    if value.len() <= ty.max_bytes as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                _ => return Err(QueryError::InvalidRow),
            }
            if encoded.len() > tablet_storage::MAX_ROW_BYTES {
                return Err(QueryError::RowTooLarge);
            }
        }
        Ok(encoded)
    }

    fn decode(&self, mut bytes: &[u8]) -> Result<OwnedRow<'_>, QueryError> {
        let mut values = Vec::with_capacity(self.layout.len());
        for slot in 0..self.layout.len() {
            let column = self.layout.column(slot).ok_or(QueryError::InvalidRow)?;
            let (&tag, rest) = bytes.split_first().ok_or(QueryError::InvalidRow)?;
            bytes = rest;
            let value = match (tag, column.ty) {
                (0, _) if column.nullable => Value::Null,
                (1, SqlType::Integer(_)) => Value::Signed(i64::from_le_bytes(take(&mut bytes)?)),
                (1, SqlType::Varchar(ty) | SqlType::Char(ty)) => Value::Text(read_bytes(&mut bytes)?.into(), ty.text),
                (1, SqlType::Text(ty)) => Value::Text(read_bytes(&mut bytes)?.into(), ty.text),
                (1, SqlType::Blob(_) | SqlType::Varbinary(_)) => {
                    Value::Binary(read_bytes(&mut bytes)?.into())
                }
                _ => return Err(QueryError::InvalidRow),
            };
            values.push(value);
        }
        if !bytes.is_empty() {
            return Err(QueryError::InvalidRow);
        }
        OwnedRow::new(&self.layout, values).map_err(|_| QueryError::InvalidRow)
    }
}

fn lob_scalar(kind: LobKind) -> ScalarType {
    match kind {
        LobKind::Tiny => ScalarType::TinyText,
        LobKind::Regular => ScalarType::Text,
        LobKind::Medium => ScalarType::MediumText,
        LobKind::Long => ScalarType::LongText,
    }
}

fn append_bytes(encoded: &mut Vec<u8>, value: &[u8]) -> Result<(), QueryError> {
    if encoded.len().saturating_add(4).saturating_add(value.len()) > tablet_storage::MAX_ROW_BYTES {
        return Err(QueryError::RowTooLarge);
    }
    let len = u32::try_from(value.len()).map_err(|_| QueryError::RowTooLarge)?;
    encoded.extend_from_slice(&len.to_le_bytes());
    encoded.extend_from_slice(value);
    Ok(())
}

fn read_bytes<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], QueryError> {
    let size = u32::from_le_bytes(take(bytes)?) as usize;
    let (value, rest) = bytes.split_at_checked(size).ok_or(QueryError::InvalidRow)?;
    *bytes = rest;
    Ok(value)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], QueryError> {
    let (head, tail) = bytes.split_first_chunk().ok_or(QueryError::InvalidRow)?;
    *bytes = tail;
    Ok(*head)
}

pub(crate) struct Access<'a> {
    pub instance: &'a Instance,
    pub snapshot: Snapshot,
    pub database: &'a [u8],
}

pub(crate) fn table_name<'a>(
    selected: &'a [u8],
    source: TableReference<'a>,
) -> Result<engine_runtime::TableName<'a>, QueryError> {
    Ok(engine_runtime::TableName {
        database: std::str::from_utf8(source.database.unwrap_or(selected))
            .map_err(|_| QueryError::Syntax)?,
        table: std::str::from_utf8(source.name).map_err(|_| QueryError::Syntax)?,
    })
}

impl Access<'_> {
    pub(crate) fn table(&self, source: TableReference<'_>) -> Result<Table, QueryError> {
        let table = self
            .instance
            .find_table(&self.snapshot, table_name(self.database, source)?)
            .map_err(QueryError::storage)?
            .ok_or(QueryError::UnknownTable)?;
        let mut table = Table::from_catalog(table)?;
        table.name = source.name.to_vec();
        Ok(table)
    }

    fn relation(&self, reference: TableReference<'_>) -> Result<(Table, catalog_metadata::Table), QueryError> {
        let name = table_name(self.database, reference)?;
        let stored = self.instance.find_table(&self.snapshot, name).map_err(QueryError::storage)?;
        let (stored, view) = match stored {
            Some(table) => (table, None),
            None => {
                let view = self.instance.find_view(&self.snapshot, name).map_err(QueryError::storage)?
                    .ok_or(QueryError::UnknownTable)?;
                let stored = match self.instance.find_table(&self.snapshot, view.source()) {
                    Ok(Some(table)) => table,
                    Ok(None) | Err(engine_runtime::Error::DatabaseNotFound) => {
                        return Err(QueryError::InvalidView);
                    }
                    Err(error) => return Err(QueryError::storage(error)),
                };
                (stored, Some(view))
            }
        };
        let mut table = Table::from_catalog(stored)?;
        table.name = reference.name.to_vec();
        let metadata = table.metadata(view.as_ref().map(|view| view.columns.as_slice()))?;
        Ok((table, metadata))
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
    ) -> Result<WriteTable<Table>, QueryError> {
        let (table, catalog) = self.relation(source)?;
        let columns = table
            .columns
            .iter()
            .enumerate()
            .map(|(slot, column)| WriteColumn {
                id: column.id,
                ty: table.layout.column(slot).unwrap().ty,
                default: table.defaults[slot]
                    .clone()
                    .map_or(ColumnDefault::Absent, ColumnDefault::Constant),
            })
            .collect();
        let fulltext = table.fulltext_indexes();
        Ok(WriteTable {
            primary_key: table.primary.integer_slot().map(|slot| table.columns[slot].id),
            catalog,
            handle: table,
            name: source.name.to_vec(),
            database: source.database.unwrap_or(self.database).to_vec(),
            columns,
            fulltext,
        })
    }
}

impl ReadCatalog for Access<'_> {
    type Metadata = Table;
    type Table = Table;
    type Index = TabletId;
    type Error = QueryError;

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<Table>, sql_engine::StatementError<QueryError>> {
        let (table, columns) = self
            .relation(source)
            .map_err(sql_engine::StatementError::Catalog)?;
        Ok(ReadTable {
            database: source.database.unwrap_or(self.database).to_vec(),
            name: source.name.to_vec(),
            columns,
            slots: table.columns.iter().map(|c| c.id).collect(),
            primary_key: table.primary.integer_slot().map(|slot| table.columns[slot].id),
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: table.indexes.iter().any(|index| {
                matches!(index.kind, IndexKind::Fulltext { .. })
            }),
            handle: table,
        })
    }

    fn authorize_select(&mut self, table: Table) -> Result<Table, QueryError> {
        Ok(table)
    }

    fn partition_ids(&self, table: &Table, name: &[u8]) -> Option<Vec<u64>> {
        let leaves = table.partition.as_ref()?.leaves(name)?;
        table.base_tablets.get(leaves).map(|tablets| tablets.iter().map(|id| id.0).collect())
    }

    fn select_partitions(&mut self, table: &mut Table, ids: &[u64]) -> Result<(), sql_engine::StatementError<QueryError>> {
        let ids = ids.iter().copied().collect::<std::collections::BTreeSet<_>>();
        let leaves = table.base_tablets.iter().enumerate().filter_map(|(ordinal, id)| {
            ids.contains(&id.0).then_some(ordinal)
        }).collect::<Vec<_>>();
        if leaves.is_empty() || leaves.len() != ids.len() {
            return Err(sql_engine::StatementError::Catalog(QueryError::InvalidRow));
        }
        table.selected_leaves = Some(leaves);
        Ok(())
    }

    fn require_base_storage(&mut self, _: &Table) -> Result<(), QueryError> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, table: &Table) -> Result<Vec<FulltextIndex>, QueryError> {
        Ok(table.fulltext_indexes())
    }
    fn find_index<V>(
        &mut self,
        table: &Table,
        _: u64,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(TabletId, V)>, QueryError> {
        if table.primary.integer_slot().is_none() {
            return Ok(None);
        }
        Ok(table
            .indexes
            .iter()
            .filter(|index| {
                matches!(index.kind, IndexKind::Secondary { .. })
                    && allowed(&index.name)
            })
            .find_map(|index| match_column(index.column).map(|value| (index.tablet, value))))
    }
}

pub(crate) struct PinnedTable {
    table: Table,
    rows: PinnedRows,
    partitions: Vec<TabletRead>,
}

impl PinnedTable {
    fn scan(&self, selection: ScanBounds) -> Result<RowCursor<'_>, QueryError> {
        Ok(RowCursor {
            table: &self.table,
            rows: scan_tablet(&self.rows.table, selection)?,
            remaining: self.partitions.iter(),
            selection,
            index_key: None,
        })
    }
}

fn scan_tablet(tablet: &TabletRead, selection: ScanBounds) -> Result<TabletScan<'_>, QueryError> {
    let (first, last) = match selection {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    };
    let first = first.map(key);
    let last = last.map(key);
    let lower = first.as_ref().map_or(Unbounded, |key| Included(key.as_slice()));
    let upper = last.as_ref().map_or(Unbounded, |key| Included(key.as_slice()));
    tablet.scan(ScanRange { lower, upper, reverse: false, limit: usize::MAX })
        .map_err(QueryError::tablet)
}

static INDEX_LAYOUT: std::sync::LazyLock<RowLayout> = std::sync::LazyLock::new(|| {
    RowLayout::new(vec![
        ColumnDesc {
            ty: SqlType::Integer(IntegerType::Signed(sql_types::IntegerWidth::Bits64)),
            nullable: false,
        };
        2
    ])
});

pub(crate) struct RowCursor<'a> {
    table: &'a Table,
    rows: TabletScan<'a>,
    remaining: std::slice::Iter<'a, TabletRead>,
    selection: ScanBounds,
    index_key: Option<i64>,
}

impl RowCursor<'_> {
    fn next_value(&mut self) -> Result<Option<std::sync::Arc<[u8]>>, QueryError> {
        loop {
            if let Some((_, row)) = self.rows.next().transpose().map_err(QueryError::tablet)? {
                return Ok(Some(row.value));
            }
            let Some(partition) = self.remaining.next() else { return Ok(None) };
            self.rows = scan_tablet(partition, self.selection)?;
        }
    }
}

impl Cursor for RowCursor<'_> {
    type Error = QueryError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        let Some(value) = self.next_value()? else { return Ok(None) };
        if let Some(secondary) = self.index_key {
            let primary = u64::from_be_bytes(
                value
                    .as_ref()
                    .try_into()
                    .map_err(|_| QueryError::InvalidRow)?,
            );
            return OwnedRow::new(
                &INDEX_LAYOUT,
                vec![
                    Value::Signed(secondary),
                    Value::Signed((primary ^ (1 << 63)) as i64),
                ],
            )
            .map(Some)
            .map_err(|_| QueryError::InvalidRow);
        }
        self.table.decode(&value).map(Some)
    }
}

impl ReadTypes for Access<'_> {
    type Table = Table;
    type Error = QueryError;
}

impl ScanReader for Access<'_> {
    type Storage = PinnedTable;
    type Cursor<'a> = RowCursor<'a> where Self: 'a;

    fn prepare(&self, table: &Table) -> Result<PinnedTable, QueryError> {
        let mut selected = table.base_tablets.iter().copied().enumerate()
            .filter_map(|(ordinal, id)| table.leaf_selected(ordinal).then_some(id));
        let first = selected.next().ok_or(QueryError::InvalidRow)?;
        let rows = self.instance.pin_table(&self.snapshot, first, &table.indexes)
            .map_err(QueryError::storage)?;
        let partitions = selected.map(|id| {
            self.instance.tablets().pin_read(id, &self.snapshot)
        }).collect::<Result<_, _>>().map_err(QueryError::tablet)?;
        Ok(PinnedTable { table: table.clone(), rows, partitions })
    }

    fn scan<'a>(
        &'a self,
        table: &'a PinnedTable,
        selection: ScanBounds,
    ) -> Result<RowCursor<'a>, QueryError> {
        table.scan(selection)
    }

 }

impl IndexReader for Access<'_> {
    type Index = TabletId;
    const INVALID_ROW: QueryError = QueryError::InvalidRow;

    fn lookup<'a>(
        &'a self,
        table: &'a PinnedTable,
        index: &'a TabletId,
        value: &Value,
    ) -> Result<RowCursor<'a>, QueryError> {
        let Value::Signed(value) = value else {
            return Err(QueryError::Unsupported);
        };
        let (_, index) = table
            .rows
            .indexes
            .iter()
            .find(|(id, _)| id == index)
            .ok_or(QueryError::InvalidRow)?;
        let mut upper = [u8::MAX; 16];
        let prefix = key(*value);
        upper[..8].copy_from_slice(&prefix);
        let rows = index
            .scan(ScanRange {
                lower: Included(&prefix),
                upper: Included(&upper),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(QueryError::tablet)?;
        Ok(RowCursor {
            table: &table.table,
            rows,
            remaining: [].iter(),
            selection: ScanBounds::Full,
            index_key: Some(*value),
        })
    }

 }

impl AnnReader for Access<'_> {
    fn ann(
        &self,
        _: &Table,
        _: &AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = QueryError>), QueryError> {
        Err::<(Vec<u64>, NoIndex), _>(QueryError::Unsupported)
    }

 }

impl PartitionedReader for Access<'_> {
    const WORKER_UNAVAILABLE: QueryError = QueryError::Unsupported;

    fn layout(storage: &PinnedTable) -> &RowLayout {
        &storage.table.layout
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a PinnedTable,
    ) -> Result<impl PartitionReader<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}

impl PartitionReader for NoIndex {
    type Error = QueryError;
    fn open(
        &self,
        _: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = QueryError> + '_, QueryError> {
        Err::<RowCursor<'_>, _>(QueryError::Unsupported)
    }
}

pub(crate) struct NoIndex;

impl CandidateLookup for NoIndex {
    type Error = QueryError;
    fn lookup(&mut self, _: u64) -> Result<Option<Value>, QueryError> {
        Err(QueryError::Unsupported)
    }
}

pub(crate) struct Writer<'a> {
    pub instance: &'a Instance,
    pub tx: &'a Transaction,
    pub statement: &'a transaction::Statement,
    pub next_heap_row: &'a mut u64,
    pub control: executor::ExecContext<'a>,
}

impl From<engine_runtime::Error> for QueryError {
    fn from(error: engine_runtime::Error) -> Self {
        Self::storage(error)
    }
}

fn index_keys<'a>(
    table: &'a Table,
    primary: &'a [u8],
    before: Option<&'a [Value]>,
    after: Option<&'a [Value]>,
) -> impl Iterator<Item = Result<IndexKeys<'a>, QueryError>> + 'a {
    table.indexes.iter().filter_map(|index| match &index.kind {
        IndexKind::Secondary { unique } => Some((index, *unique)),
        IndexKind::DocumentMapping => Some((index, true)),
        IndexKind::Fulltext { .. } => None,
    }).map(move |(index, unique)| {
        let encode = |row| table.index_key(index.column, unique, primary, row);
        Ok(IndexKeys {
            index,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
}

impl Writer<'_> {
    fn lock_insert_key(&self, target: transaction::WriteTarget, key: &[u8]) -> Result<(), QueryError> {
        let engine = self.instance.engine();
        let keys = &[key];
        match engine.lock_statement_batch(self.tx, self.statement, target, keys) {
            Ok(()) => Ok(()),
            Err(transaction::Error::Conflict) => {
                let wait = engine.watch_statement_write_blocker(self.tx, self.statement, target, keys)
                    .map_err(QueryError::Transaction)?;
                Err(QueryError::RowConflict(wait))
            }
            Err(error) => Err(QueryError::Transaction(error)),
        }
    }

    fn new_row_id(&mut self, ordinal: Option<usize>) -> Result<Value, QueryError> {
        self.control.check()?;
        // Transaction IDs are reserved durably before the engine admits writes.
        *self.next_heap_row = self.next_heap_row.checked_add(1).ok_or(QueryError::InvalidRow)?;
        let mut id = [0; 16];
        id[..8].copy_from_slice(&self.tx.id().0.to_be_bytes());
        let sequence = match ordinal {
            Some(ordinal) => self.next_heap_row.checked_mul(engine_runtime::MAX_PARTITIONS as u64)
                .and_then(|seq| seq.checked_add(ordinal as u64)).ok_or(QueryError::InvalidRow)?,
            None => *self.next_heap_row,
        };
        id[8..].copy_from_slice(&sequence.to_be_bytes());
        Ok(Value::Binary(id.as_slice().into()))
    }

    fn insert_row(&self, table: &Table, key: &RowKey, row: &[Value]) -> Result<(), QueryError> {
        let value = table.encode(row)?;
        self.mutate(table, RowWrite::Insert { key: key.as_ref(), value: &value }, None, Some(row))
    }

    fn delete_row(&self, table: &Table, key: &RowKey, row: &[Value]) -> Result<(), QueryError> {
        let old = table.encode(row)?;
        self.mutate(table, RowWrite::Delete { key: key.as_ref(), before: &old }, Some(row), None)
    }

    fn mutate(
        &self,
        table: &Table,
        change: RowWrite<'_>,
        before: Option<&[Value]>,
        after: Option<&[Value]>,
    ) -> Result<(), QueryError> {
        let primary = match &change {
            RowWrite::Insert { key, .. } | RowWrite::Update { key, .. } | RowWrite::Delete { key, .. } => *key,
        };
        let ordinal = table.partition_of(before.or(after).ok_or(QueryError::InvalidRow)?)?;
        self.instance.write_row(
            self.tx, self.statement, table.write_targets[ordinal], change,
            index_keys(table, primary, before, after),
        )?;
        for index in &table.indexes {
            if matches!(&index.kind, IndexKind::Fulltext { .. }) {
                fulltext::maintain(self, table, index, primary, before, after)?;
            }
        }
        Ok(())
    }
}

impl StatementWriter for Writer<'_> {
    type Storage = PinnedTable;
    type Row<'row> = OwnedRow<'row>;
    type Error = QueryError;
    fn layout(storage: &PinnedTable) -> &RowLayout {
        &storage.table.layout
    }
    fn column_id(storage: &PinnedTable, slot: usize) -> u64 {
        storage.table.columns[slot].id
    }

    fn row_key(storage: &PinnedTable, row: &[Value]) -> Result<Vec<u8>, QueryError> {
        Ok(storage.table.primary_key(row)?.as_ref().to_vec())
    }

    fn fulltext<'a>(
        &'a self, storage: &'a PinnedTable, search: &physical_plan::FulltextSearch,
        query: row_data::ValueRef<'_>, control: executor::ExecContext<'a>,
        reserve: &mut impl FnMut(usize) -> Result<(), executor::MemoryLimit>,
    ) -> Result<impl executor::FulltextSource<Error = QueryError> + 'a, QueryError> {
        let snapshot = self.instance.engine().statement_snapshot(self.statement)
            .map_err(QueryError::Transaction)?;
        fulltext_read::open_source(self.instance, &snapshot, &storage.table, search, query, control, reserve)
    }

    fn visit(
        &self,
        storage: &PinnedTable,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut rows = storage.scan(selection)?;
        while let Some(value) = rows.next_value()? {
            consume(storage.table.decode(&value)?)?;
        }
        Ok(())
    }

    fn lock_row(&self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let table = &storage.table;
        let key = table.primary_key(row)?;
        let ordinal = table.partition_of(row)?;
        self.lock_insert_key(table.write_targets[ordinal].write_target(), key.as_ref())
    }

    fn conflicting_rows<'row>(
        &self, storage: &'row PinnedTable, row: &[Value],
    ) -> Result<Vec<OwnedRow<'row>>, QueryError> {
        let table = &storage.table;
        let ordinal = table.partition_of(row)?;
        let primary = if matches!(table.primary, PrimaryKey::Heap(_)) {
            None
        } else {
            let key = table.primary_key(row)?;
            self.lock_insert_key(table.write_targets[ordinal].write_target(), key.as_ref())?;
            Some(key)
        };
        let mut secondary = Vec::new();
        for index in &table.indexes {
            if matches!(index.kind, IndexKind::Secondary { unique: true }) {
                if let Some(key) = table.index_key(index.column, true, &[], row)? {
                    self.lock_insert_key(index.tablet.into(), &key)?;
                    secondary.push((index.tablet, key));
                }
            }
        }
        if primary.is_none() && secondary.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = self.instance.engine().statement_current_snapshot(self.tx, self.statement)
            .map_err(QueryError::Transaction)?;
        let tablets = self.instance.tablets();
        let base = tablets.pin_read(table.base_tablets[ordinal], &snapshot)?;
        let mut conflicts = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        if let Some(key) = &primary {
            if let Some(old) = base.get_many(&[key.as_ref()])?.pop().flatten() {
                seen.insert(key.as_ref().to_vec());
                conflicts.push(table.decode(&old.value)?);
            }
        }
        for (index, key) in secondary {
            let read = tablets.pin_read(index, &snapshot)?;
            let Some(posting) = read.get_many(&[&key])?.pop().flatten() else { continue };
            if seen.insert(posting.value.to_vec()) {
                let old = base.get_many(&[&posting.value])?.pop().flatten().ok_or(QueryError::InvalidRow)?;
                conflicts.push(table.decode(&old.value)?);
            }
        }
        Ok(conflicts)
    }

    fn insert(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let table = &storage.table;
        let mut materialized;
        let row = if let Some(slot) = table.primary.generated_slot() {
            if !matches!(row.get(slot), Some(Value::Null)) {
                return Err(QueryError::InvalidRow);
            }
            materialized = row.to_vec();
            let ordinal = table.partition_of(row)?;
            materialized[slot] = self.new_row_id(table.partition.is_some().then_some(ordinal))?;
            &materialized
        } else {
            row
        };
        let key = table.primary_key(row)?;
        self.insert_row(table, &key, row)
    }

    fn delete(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let key = storage.table.primary_key(row)?;
        self.delete_row(&storage.table, &key, row)
    }

    fn update(
        &mut self,
        storage: &PinnedTable,
        before: &[Value],
        after: &[Value],
        _: &[u64],
    ) -> Result<(), QueryError> {
        let table = &storage.table;
        let key = table.primary_key(before)?;
        let new_key = table.primary_key(after)?;
        let ordinal = table.partition_of(after)?;
        let moved = table.partition_of(before)? != ordinal;
        if key.as_ref() != new_key.as_ref() || moved {
            self.delete_row(table, &key, before)?;
            if let Some(slot) = table.primary.generated_slot() {
                // A row that moves has a separate document identity from the old key.
                let mut materialized = after.to_vec();
                materialized[slot] = self.new_row_id(table.partition.is_some().then_some(ordinal))?;
                let key = table.primary_key(&materialized)?;
                return self.insert_row(table, &key, &materialized);
            }
            return self.insert_row(table, &new_key, after);
        }
        let old = table.encode(before)?;
        let new = table.encode(after)?;
        self.mutate(
            table,
            RowWrite::Update { key: key.as_ref(), before: &old, after: &new },
            Some(before), Some(after),
        )
    }
}
