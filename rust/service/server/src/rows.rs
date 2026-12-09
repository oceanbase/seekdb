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
use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex};
use executor::{
    CandidateLookup, Cursor, FulltextSource, PartitionReader, StatementReader, StatementWriter,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use physical_plan::{AnnSearch, FulltextSearch, RowSelection};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_engine::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType};
use tablet_storage::{TabletRead, TabletScan};
use transaction::{Mutation, ScanRange, Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use engine_runtime::Instance;

const BOUNDS: sql_engine::StackBounds = sql_engine::StackBounds {
    low: 0,
    high: usize::MAX,
};

#[derive(Clone)]
pub(crate) struct Table {
    tablet: TabletId,
    write_target: transaction::WriteTarget,
    revision: i64,
    indexes: Vec<engine_runtime::Index>,
    layout: RowLayout,
    columns: Vec<Column>,
}

impl Table {
    pub(crate) fn layout_for(
        columns: Vec<ColumnDefinition>,
    ) -> Result<(RowLayout, Vec<Column>), QueryError> {
        if columns
            .first()
            .is_none_or(|column| column.key_position != 1)
            || columns
                .iter()
                .skip(1)
                .any(|column| column.key_position != 0)
        {
            return Err(QueryError::Unsupported);
        }
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        for (slot, c) in columns.into_iter().enumerate() {
            if c.generated
                || !c.visible
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.has_current_default
            {
                return Err(QueryError::Unsupported);
            }
            let (scalar, collation, chars) = match c.data_type {
                ColumnKind::Signed(width) => {
                    (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
                }
                ColumnKind::Utf8mb4 if slot != 0 => (ScalarType::Varchar, 45, true),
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
            typed.push(ColumnDesc {
                ty: ty
                    .sql_type(CollationCoercibility::Implicit)
                    .ok_or(QueryError::Unsupported)?,
                nullable,
            });
            metadata.push(Column {
                id: c.storage.id,
                name: c.name,
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            });
        }
        Ok((RowLayout::new(typed), metadata))
    }

    pub(crate) fn revision(&self) -> std::num::NonZeroU64 {
        self.write_target
            .schema_version
            .expect("catalog tables have a revision")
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
            id: self.tablet.0,
            version: self.revision,
            has_triggers: false,
            columns: self.columns.clone(),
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
                (SqlType::Varchar(ty), Value::Text(value, _))
                    if std::str::from_utf8(value)
                        .is_ok_and(|s| s.chars().count() <= ty.max_chars as usize) =>
                {
                    append_bytes(&mut encoded, value)?;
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
                (1, SqlType::Varchar(ty)) => Value::Text(read_bytes(&mut bytes)?.into(), ty.text),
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

fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

fn row_key(row: &[Value]) -> Result<[u8; 8], QueryError> {
    match row.first() {
        Some(Value::Signed(value)) => Ok(key(*value)),
        _ => Err(QueryError::InvalidRow),
    }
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
        let sql_engine::TextStatement::Sql(parsed) =
            sql_engine::parse_text(&table.definition, BOUNDS)
                .map_err(|_| QueryError::InvalidRow)?
        else {
            return Err(QueryError::InvalidRow);
        };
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
            .bind_elements_for_storage::<()>(true)
            .map_err(|_| QueryError::InvalidRow)?;
        let (layout, columns) = Table::layout_for(columns.columns)?;
        Ok(Table {
            tablet: table.tablet,
            write_target: table.write_target(),
            revision: i64::try_from(table.revision.get()).map_err(|_| QueryError::InvalidRow)?,
            layout,
            columns,
            indexes: table.indexes,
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
                default: ColumnDefault::Absent,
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
    type Table = Table;
    type Index = TabletId;
    type Error = QueryError;

    fn resolve(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<Table>, sql_engine::QueryError<QueryError>> {
        let table = self
            .table(source)
            .map_err(sql_engine::QueryError::Catalog)?;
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
    read: TabletRead,
    indexes: Vec<(TabletId, TabletRead)>,
}

impl PinnedTable {
    fn scan(&self, selection: RowSelection) -> Result<RowCursor<'_>, QueryError> {
        let (first, last) = match selection {
            RowSelection::Full => (None, None),
            RowSelection::PrimaryKey(key) => (Some(key), Some(key)),
            RowSelection::PrimaryRange { first, last } => (Some(first), Some(last)),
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
            .read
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

impl StatementReader for Access<'_> {
    type Table = Table;
    type Storage = PinnedTable;
    type Index = TabletId;
    type Cursor<'a>
        = RowCursor<'a>
    where
        Self: 'a;
    type Error = QueryError;
    const INVALID_ROW: QueryError = QueryError::InvalidRow;
    const WORKER_UNAVAILABLE: QueryError = QueryError::Unsupported;

    fn prepare(&mut self, table: &Table) -> Result<PinnedTable, QueryError> {
        let read = self
            .instance
            .tablets()
            .pin_read(table.tablet, &self.snapshot)
            .map_err(QueryError::tablet)?;
        let indexes = table
            .indexes
            .iter()
            .map(|index| {
                let read = self
                    .instance
                    .tablets()
                    .pin_read(index.tablet, &self.snapshot)
                    .map_err(QueryError::tablet)?;
                Ok((index.tablet, read))
            })
            .collect::<Result<_, QueryError>>()?;
        Ok(PinnedTable {
            table: table.clone(),
            read,
            indexes,
        })
    }

    fn layout(storage: &PinnedTable) -> &RowLayout {
        &storage.table.layout
    }
    fn scan<'a>(
        &'a self,
        table: &'a PinnedTable,
        selection: RowSelection,
    ) -> Result<RowCursor<'a>, QueryError> {
        table.scan(selection)
    }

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

    fn ann(
        &self,
        _: &Table,
        _: &AnnSearch,
        _: u64,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = QueryError>), QueryError> {
        Err::<(Vec<u64>, NoIndex), _>(QueryError::Unsupported)
    }

    fn fulltext(
        &self,
        _: &Table,
        _: &FulltextSearch,
    ) -> Result<impl FulltextSource<Error = QueryError>, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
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

struct NoIndex;

impl CandidateLookup for NoIndex {
    type Error = QueryError;
    fn lookup(&mut self, _: u64) -> Result<Option<Value>, QueryError> {
        Err(QueryError::Unsupported)
    }
    fn check_cancelled(&self) -> Result<(), QueryError> {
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
    fn check_cancelled(&self) -> Result<(), QueryError> {
        Err(QueryError::Unsupported)
    }
    fn rank_error(&self, _: RankError) -> QueryError {
        QueryError::Unsupported
    }
}

pub(crate) struct Writer<'a> {
    pub instance: &'a Instance,
    pub tx: &'a Transaction,
    pub statement: &'a transaction::Statement,
}

impl Writer<'_> {
    fn indexes(
        &self,
        table: &Table,
        primary: &[u8],
        before: Option<&[Value]>,
        after: Option<&[Value]>,
    ) -> Result<(), QueryError> {
        let engine = self.instance.engine();
        for index in &table.indexes {
            let old = before
                .map(|row| table.index_key(index.column, index.unique, primary, row))
                .transpose()?
                .flatten();
            let new = after
                .map(|row| table.index_key(index.column, index.unique, primary, row))
                .transpose()?
                .flatten();
            if old == new {
                continue;
            }
            if let Some(key) = &old {
                engine
                    .write_statement_batch(
                        self.tx,
                        self.statement,
                        index.tablet,
                        &[Mutation::delete_row(key, Some(key), primary)],
                    )
                    .map_err(QueryError::Transaction)?;
            }
            if let Some(key) = &new {
                if index.unique {
                    self.instance
                        .tablets()
                        .insert_batch(
                            engine,
                            self.tx,
                            self.statement,
                            index.tablet.into(),
                            &[Mutation::insert(key, primary)],
                        )
                        .map_err(QueryError::tablet)?;
                } else {
                    engine
                        .write_statement_batch(
                            self.tx,
                            self.statement,
                            index.tablet,
                            &[Mutation::put(key, primary)],
                        )
                        .map_err(QueryError::Transaction)?;
                }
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

    fn visit(
        &mut self,
        storage: &PinnedTable,
        selection: RowSelection,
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
        self.instance
            .tablets()
            .insert_batch(
                self.instance.engine(),
                self.tx,
                self.statement,
                storage.table.write_target,
                &[Mutation::insert(&key, &value)],
            )
            .map_err(QueryError::tablet)?;
        self.indexes(&storage.table, &key, None, Some(row))
    }

    fn delete(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        let key = row_key(row)?;
        let old = storage.table.encode(row)?;
        self.instance
            .engine()
            .write_statement_batch(
                self.tx,
                self.statement,
                storage.table.write_target,
                &[Mutation::delete_row(&key, Some(&key), &old)],
            )
            .map_err(QueryError::Transaction)?;
        self.indexes(&storage.table, &key, Some(row), None)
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
        self.instance
            .engine()
            .write_statement_batch(
                self.tx,
                self.statement,
                storage.table.write_target,
                &[Mutation::update(&key, &new, &old)],
            )
            .map_err(QueryError::Transaction)?;
        self.indexes(&storage.table, &key, Some(before), Some(after))
    }
}
