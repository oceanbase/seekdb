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

use std::cell::RefCell;
use std::ops::{
    Bound::{Included, Unbounded},
    Deref, RangeInclusive,
};
use std::sync::Arc;

use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};
use catalog_metadata::native_table::{ColumnLifetime, VersionedColumns};
use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex};
use executor::{
    CandidateLookup, Cursor, FulltextSource, PartitionReader, AnnReader, FulltextReader, IndexReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader, StatementWriter,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value, ValueRef};
use sql_engine::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType};
use storage_engine::{DirectoryDurability, Error, SegmentSize, StorageDirectory, StorageEngine, StorageOptions};
use tablet_storage::TabletScan;
use transaction::{ScanRange, Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use native_catalog::Catalog;
mod mutations;
use mutations::{IndexKeys, PinnedRows, RowWrite};

/// Shared handle for user tables and their indexes.
#[derive(Clone)]
pub(crate) struct RowStore(Arc<StorageEngine>);

impl RowStore {
    pub(crate) fn open(directory: StorageDirectory, metadata: storage_metadata::Store) -> Result<Self, Error> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Standard,
            table_layout: tablet_storage::TableLayout::default(),
            directory_durability: DirectoryDurability::Required,
        };
        let engine = StorageEngine::open_directory(directory, options, metadata, &mut Default::default())?;
        Ok(Self(Arc::new(engine)))
    }
}

impl Deref for RowStore {
    type Target = StorageEngine;

    fn deref(&self) -> &StorageEngine {
        &self.0
    }
}

pub(crate) struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
}

// Unversioned rows begin with the first column's null/present tag (0 or 1).
const VERSIONED_ROW: u8 = 2;

struct StoredColumn {
    descriptor: ColumnDesc,
    lifetime: ColumnLifetime,
    visible: bool,
}

struct RowHistory {
    generation: u32,
    stored: Vec<StoredColumn>,
}

#[derive(Clone)]
pub(crate) struct Table {
    relation: native_catalog::RelationId,
    tablet: TabletId,
    write_target: transaction::WriteTarget,
    revision: i64,
    indexes: Vec<native_catalog::Index>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
    history: Option<std::sync::Arc<RowHistory>>,
}

impl Table {
    pub(crate) fn identity(&self) -> (TabletId, u64) {
        (self.tablet, self.revision as u64)
    }

    pub(crate) fn max_primary_key(&self) -> Option<u64> {
        match self.layout.column(0)?.ty {
            SqlType::Integer(IntegerType::Signed(width)) => Some(width.unsigned_max() >> 1),
            _ => None,
        }
    }

    pub(crate) fn layout_for<'a>(
        columns: impl IntoIterator<Item = &'a ColumnDefinition>,
    ) -> Result<TableLayout, QueryError> {
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        for (slot, c) in columns.into_iter().enumerate() {
            if c.key_position != i64::from(slot == 0)
                || c.generated
                || !c.visible
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.current_default_is_expression
            {
                return Err(QueryError::Unsupported);
            }
            let (scalar, collation, chars) = match c.data_type {
                ColumnKind::Signed(width) => {
                    (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
                }
                ColumnKind::Utf8mb4 if slot != 0 => (ScalarType::Varchar, 45, true),
                ColumnKind::Utf8mb4Char if slot != 0 => (ScalarType::Character, 45, true),
                ColumnKind::Varbinary if slot != 0 => (ScalarType::Varchar, 63, false),
                ColumnKind::Text(kind) if slot != 0 => (lob_scalar(kind), 45, false),
                ColumnKind::Blob(kind) if slot != 0 => (lob_scalar(kind), 63, false),
                _ => return Err(QueryError::Unsupported),
            };
            let nullable = c.nullable && slot != 0;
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
                name: c.name.clone(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            });
        }
        if typed.is_empty() {
            return Err(QueryError::Unsupported);
        }
        Ok(TableLayout {
            layout: RowLayout::new(typed),
            columns: metadata,
            defaults,
        })
    }

    pub(crate) fn catalog_identity(&self) -> (native_catalog::RelationId, std::num::NonZeroU64) {
        let revision = self.write_target.schema_version.expect("catalog tables have a revision");
        (self.relation, revision)
    }

    pub(crate) fn index_column(&self, name: &[u8]) -> Result<u64, QueryError> {
        for (slot, column) in self.columns.iter().enumerate().skip(1) {
            if catalog_metadata::name_matches(false, &column.name, name)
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

    pub(crate) fn backfill_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, QueryError> {
        let row = self
            .decode(row)
            .map_err(|_| QueryError::catalog(native_catalog::Error::InvalidCatalog))?;
        self.index_key(column, unique, primary, row.values())
            .map_err(|_| QueryError::catalog(native_catalog::Error::InvalidCatalog))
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

    fn metadata(&self) -> catalog_metadata::Table {
        catalog_metadata::Table {
            id: self.relation.0,
            version: self.revision,
            has_triggers: false,
            columns: self.columns.clone(),
        }
    }

    fn encode(&self, values: &[Value]) -> Result<Vec<u8>, QueryError> {
        let mut encoded = Vec::new();
        if let Some(history) = &self.history {
            encoded.push(VERSIONED_ROW);
            encoded.extend_from_slice(&history.generation.to_le_bytes());
        }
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
        let generation = match bytes.strip_prefix(&[VERSIONED_ROW]) {
            Some(rest) => {
                bytes = rest;
                u32::from_le_bytes(take(&mut bytes)?)
            }
            None => 0,
        };
        let mut values = Vec::with_capacity(self.layout.len());
        let current = self.history.as_ref().map_or(0, |history| history.generation);
        if generation == current {
            for slot in 0..self.layout.len() {
                let column = self.layout.column(slot).ok_or(QueryError::InvalidRow)?;
                values.push(decode_value(&mut bytes, column)?.into_owned());
            }
        } else {
            let history = self.history.as_ref().filter(|history| generation < history.generation)
                .ok_or(QueryError::InvalidRow)?;
            for column in &history.stored {
                if column.lifetime.contains(generation) {
                    let value = decode_value(&mut bytes, &column.descriptor)?;
                    if column.visible {
                        values.push(value.into_owned());
                    }
                } else if column.visible {
                    values.push(self.defaults[values.len()].clone().unwrap_or(Value::Null));
                }
            }
        }

        if !bytes.is_empty() {
            return Err(QueryError::InvalidRow);
        }
        OwnedRow::new(&self.layout, values).map_err(|_| QueryError::InvalidRow)
    }

    pub(crate) fn validate_columns(schema: &VersionedColumns) -> Result<(), QueryError> {
        Self::layout_for(schema.columns.iter().map(|column| &column.definition)).map(|_| ())
    }

    fn versioned_layout(schema: VersionedColumns) -> Result<(TableLayout, Option<RowHistory>), QueryError> {
        let full = Self::layout_for(schema.columns.iter().map(|column| &column.definition))?;
        if schema.generation == 0 {
            return Ok((full, None));
        }
        let mut descriptors = Vec::new();
        let mut columns = Vec::new();
        let mut defaults = Vec::new();
        let mut stored = Vec::new();
        for (slot, ((metadata, default), lifetime)) in full.columns.into_iter()
            .zip(full.defaults).zip(schema.columns.into_iter().map(|column| column.lifetime)).enumerate()
        {
            let descriptor = *full.layout.column(slot).ok_or(QueryError::InvalidRow)?;
            let visible = lifetime.contains(schema.generation);
            stored.push(StoredColumn { descriptor, lifetime, visible });
            if visible {
                descriptors.push(descriptor);
                columns.push(metadata);
                defaults.push(default);
            }
        }
        Ok((
            TableLayout { layout: RowLayout::new(descriptors), columns, defaults },
            Some(RowHistory { generation: schema.generation, stored }),
        ))
    }
}

fn decode_value<'a>(bytes: &mut &'a [u8], column: &ColumnDesc) -> Result<ValueRef<'a>, QueryError> {
    let (&tag, rest) = bytes.split_first().ok_or(QueryError::InvalidRow)?;
    *bytes = rest;
    Ok(match (tag, column.ty) {
        (0, _) if column.nullable => ValueRef::Null,
        (1, SqlType::Integer(_)) => ValueRef::Signed(i64::from_le_bytes(take(bytes)?)),
        (1, SqlType::Varchar(ty) | SqlType::Char(ty)) => ValueRef::Text(read_bytes(bytes)?, ty.text),
        (1, SqlType::Text(ty)) => ValueRef::Text(read_bytes(bytes)?, ty.text),
        (1, SqlType::Blob(_) | SqlType::Varbinary(_)) => ValueRef::Binary(read_bytes(bytes)?),
        _ => return Err(QueryError::InvalidRow),
    })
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

fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

fn row_key(row: &[Value]) -> Result<[u8; 8], QueryError> {
    match row.first() {
        Some(Value::Signed(value)) => Ok(key(*value)),
        _ => Err(QueryError::InvalidRow),
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RelationDependency {
    database: String,
    name: String,
    id: native_catalog::RelationId,
}

pub(crate) struct Access<'a> {
    pub instance: &'a RowStore,
    pub snapshot: Snapshot,
    pub database: &'a [u8],
    pub dependencies: Option<&'a RefCell<Vec<RelationDependency>>>,
}

pub(crate) fn table_name<'a>(
    selected: &'a [u8],
    source: TableReference<'a>,
) -> Result<native_catalog::TableName<'a>, QueryError> {
    let qualifier = source.database;
    if qualifier.is_some_and(crate::system_view::reserved_schema) {
        return Err(QueryError::UnknownTable);
    }
    Ok(native_catalog::TableName {
        database: std::str::from_utf8(qualifier.filter(|schema| !schema.eq_ignore_ascii_case(b"public")).unwrap_or(selected))
            .map_err(|_| QueryError::Syntax)?,
        table: std::str::from_utf8(source.name).map_err(|_| QueryError::Syntax)?,
    })
}

pub(crate) fn table_columns(definition: &[u8]) -> Result<VersionedColumns, QueryError> {
    match VersionedColumns::decode(definition).map_err(|_| QueryError::InvalidRow)? {
        Some(columns) => Ok(columns),
        None => Ok(VersionedColumns::initial(legacy_columns(definition)?)),
    }
}

// Instances created before typed definitions stored their CREATE TABLE SQL.
fn legacy_columns(definition: &[u8]) -> Result<Vec<ColumnDefinition>, QueryError> {
    let parsed = sql_engine::parse_statement(
        definition,
        sql_engine::StackBounds { low: 0, high: usize::MAX },
        Default::default(),
    ).map_err(|_| QueryError::Unsupported)?;
    let sql_engine::Statement::Ddl(sql_engine::DdlStatement::CreateTable(create)) = parsed
        .classify::<()>()
        .map_err(|_| QueryError::InvalidRow)?
    else {
        return Err(QueryError::InvalidRow);
    };
    let elements = create
        .bind_elements_for_storage::<()>(true)
        .map_err(|_| QueryError::InvalidRow)?;
    Ok(elements.columns)
}

impl Access<'_> {
    pub(crate) fn check_dependencies(&self, dependencies: &[RelationDependency]) -> Result<(), QueryError> {
        for dependency in dependencies {
            let name = native_catalog::TableName {
                database: &dependency.database,
                table: &dependency.name,
            };
            let table = Catalog::new(self.instance).find_table(&self.snapshot, name);
            match table {
                Ok(Some(table)) if table.id == dependency.id => {}
                Ok(_) | Err(native_catalog::Error::DatabaseNotFound) => {
                    return Err(QueryError::ChangedRelation);
                }
                Err(error) => return Err(QueryError::catalog(error)),
            }
        }
        Ok(())
    }

    pub(crate) fn table(&self, source: TableReference<'_>) -> Result<Table, QueryError> {
        let name = table_name(self.database, source)?;
        let table = Catalog::new(self.instance)
            .find_table(&self.snapshot, name)
            .map_err(QueryError::catalog)?
            .ok_or(QueryError::UnknownTable)?;
        if let Some(dependencies) = self.dependencies {
            let dependency = RelationDependency {
                database: name.database.into(),
                name: name.table.into(),
                id: table.id,
            };
            let mut dependencies = dependencies.borrow_mut();
            if !dependencies.contains(&dependency) {
                dependencies.push(dependency);
            }
        }
        let schema = table_columns(&table.definition)?;
        let (TableLayout { layout, columns, defaults }, history) = Table::versioned_layout(schema)?;
        Ok(Table {
            relation: table.id,
            tablet: table.tablet,
            write_target: table.write_target(),
            revision: i64::try_from(table.revision.get()).map_err(|_| QueryError::InvalidRow)?,
            layout,
            columns,
            defaults,
            indexes: table.indexes,
            history: history.map(std::sync::Arc::new),
        })
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
    ) -> Result<WriteTable<Table>, QueryError> {
        let table = self.table(source)?;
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
        Ok(WriteTable {
            catalog: table.metadata(),
            handle: table,
            name: source.name.to_vec(),
            database: source.database.unwrap_or(self.database).to_vec(),
            columns,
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
        let table = self
            .table(source)
            .map_err(sql_engine::StatementError::Catalog)?;
        Ok(ReadTable {
            database: source.database.unwrap_or(self.database).to_vec(),
            name: source.name.to_vec(),
            columns: table.metadata(),
            slots: table.columns.iter().map(|c| c.id).collect(),
            primary_key: Some(table.columns[0].id),
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: false,
            handle: table,
        })
    }

    fn authorize_select(&mut self, table: Table) -> Result<Table, QueryError> {
        Ok(table)
    }

    fn require_base_storage(&mut self, _: &Table) -> Result<(), QueryError> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &Table) -> Result<Vec<FulltextIndex>, QueryError> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        table: &Table,
        _: u64,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(TabletId, V)>, QueryError> {
        Ok(table
            .indexes
            .iter()
            .filter(|index| allowed(&index.name))
            .find_map(|index| match_column(index.column).map(|value| (index.tablet, value))))
    }
}

pub(crate) struct PinnedTable {
    table: Table,
    rows: PinnedRows,
}

impl PinnedTable {
    fn scan(&self, selection: ScanBounds) -> Result<RowCursor<'_>, QueryError> {
        let (first, last) = match selection {
            ScanBounds::Full => (None, None),
            ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
            ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
        };
        let first = first.map(key);
        let last = last.map(key);
        let lower = first
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let upper = last
            .as_ref()
            .map_or(Unbounded, |key| Included(key.as_slice()));
        let rows = self
            .rows
            .table
            .scan(ScanRange {
                lower,
                upper,
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(QueryError::tablet)?;
        Ok(RowCursor {
            table: &self.table,
            rows,
            index_key: None,
        })
    }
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
    index_key: Option<i64>,
}

impl Cursor for RowCursor<'_> {
    type Error = QueryError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        let Some((_, row)) = self.rows.next().transpose().map_err(QueryError::tablet)? else {
            return Ok(None);
        };
        if let Some(secondary) = self.index_key {
            let primary = u64::from_be_bytes(
                row.value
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
        self.table.decode(&row.value).map(Some)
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
        let rows = self
            .instance
            .pin_table(&self.snapshot, table.tablet, table.indexes.iter().map(|index| index.tablet))?;
        Ok(PinnedTable {
            table: table.clone(),
            rows,
        })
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

impl FulltextReader for Access<'_> {
    fn fulltext(
        &self,
        _: &Table,
        _: &FulltextSearch,
    ) -> Result<impl FulltextSource<Error = QueryError>, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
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

impl Source for NoIndex {
    fn corpus_stats(&mut self) -> Result<CorpusStats, RankError> {
        Err(RankError::Invalid)
    }
    fn document_frequency(&mut self, _: usize) -> Result<DocumentCount, RankError> {
        Err(RankError::Invalid)
    }
    fn postings(
        &mut self,
        _: usize,
        _: Start,
        _: &mut [Posting],
    ) -> Result<(usize, bool), RankError> {
        Err(RankError::Invalid)
    }
}

impl FulltextSource for NoIndex {
    type Error = QueryError;
    fn terms(&self) -> usize {
        0
    }
    fn lookup_document(&mut self, _: DocId) -> Result<Option<Value>, QueryError> {
        Err(QueryError::Unsupported)
    }
    fn rank_error(&self, _: RankError) -> QueryError {
        QueryError::Unsupported
    }
}

pub(crate) struct Writer<'a> {
    pub instance: &'a RowStore,
    pub tx: &'a Transaction,
    pub statement: &'a transaction::Statement,
}

fn index_keys<'a>(
    table: &'a Table,
    primary: &'a [u8],
    before: Option<&'a [Value]>,
    after: Option<&'a [Value]>,
) -> impl Iterator<Item = Result<IndexKeys, QueryError>> + 'a {
    table.indexes.iter().map(move |index| {
        let encode = |row| table.index_key(index.column, index.unique, primary, row);
        Ok(IndexKeys {
            tablet: index.tablet,
            unique: index.unique,
            before: before.map(encode).transpose()?.flatten(),
            after: after.map(encode).transpose()?.flatten(),
        })
    })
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

    fn visit(
        &mut self,
        storage: &PinnedTable,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut rows = storage.scan(selection)?;
        for item in &mut rows.rows {
            let (_, row) = item.map_err(QueryError::tablet)?;
            consume(storage.table.decode(&row.value)?)?;
        }
        Ok(())
    }

    fn insert(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let key = row_key(row)?;
        let value = storage.table.encode(row)?;
        self.instance.write_row(
            self.tx,
            self.statement,
            storage.table.write_target,
            RowWrite::Insert {
                key: &key,
                value: &value,
            },
            index_keys(&storage.table, &key, None, Some(row)),
        )
    }

    fn delete(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let key = row_key(row)?;
        let old = storage.table.encode(row)?;
        self.instance.write_row(
            self.tx,
            self.statement,
            storage.table.write_target,
            RowWrite::Delete {
                key: &key,
                before: &old,
            },
            index_keys(&storage.table, &key, Some(row), None),
        )
    }

    fn update(
        &mut self,
        storage: &PinnedTable,
        before: &[Value],
        after: &[Value],
        _: &[u64],
    ) -> Result<(), QueryError> {
        let key = row_key(before)?;
        let old = storage.table.encode(before)?;
        let new = storage.table.encode(after)?;
        self.instance.write_row(
            self.tx,
            self.statement,
            storage.table.write_target,
            RowWrite::Update {
                key: &key,
                before: &old,
                after: &new,
            },
            index_keys(&storage.table, &key, Some(before), Some(after)),
        )
    }
}
