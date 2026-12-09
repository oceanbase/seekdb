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
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, SqlType};
use tablet_storage::{TabletRead, TabletScan};
use transaction::{Mutation, ScanRange, Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use engine_runtime::Instance;

pub(crate) const DATABASE: &[u8] = b"test";

const BOUNDS: sql_engine::StackBounds = sql_engine::StackBounds {
    low: 0,
    high: usize::MAX,
};

#[derive(Clone)]
pub(crate) struct Table {
    tablet: TabletId,
    write_target: transaction::WriteTarget,
    revision: i64,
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
                    let len = u32::try_from(value.len()).map_err(|_| QueryError::InvalidRow)?;
                    encoded.extend_from_slice(&len.to_le_bytes());
                    encoded.extend_from_slice(value);
                }
                _ => return Err(QueryError::InvalidRow),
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
                (1, SqlType::Varchar(ty)) => {
                    let size = u32::from_le_bytes(take(&mut bytes)?) as usize;
                    let (value, rest) =
                        bytes.split_at_checked(size).ok_or(QueryError::InvalidRow)?;
                    bytes = rest;
                    Value::Text(value.into(), ty.text)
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
}

impl Access<'_> {
    fn table(&self, source: TableReference<'_>) -> Result<Table, QueryError> {
        if source.database.is_some_and(|database| database != DATABASE) {
            return Err(QueryError::Unsupported);
        }
        let name = std::str::from_utf8(source.name).map_err(|_| QueryError::Syntax)?;
        let table = self
            .instance
            .find_table(&self.snapshot, name)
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
            .bind_elements::<()>()
            .map_err(|_| QueryError::InvalidRow)?;
        let (layout, columns) = Table::layout_for(columns.columns)?;
        Ok(Table {
            tablet: table.tablet,
            write_target: table.write_target(),
            revision: i64::try_from(table.revision.get()).map_err(|_| QueryError::InvalidRow)?,
            layout,
            columns,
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
            database: DATABASE.to_vec(),
            columns,
        })
    }
}

impl ReadCatalog for Access<'_> {
    type Table = Table;
    type Index = ();
    type Error = QueryError;

    fn resolve(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<Table>, sql_engine::QueryError<QueryError>> {
        let table = self
            .table(source)
            .map_err(sql_engine::QueryError::Catalog)?;
        Ok(ReadTable {
            database: DATABASE.to_vec(),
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
        _: &Table,
        _: u64,
        _: impl Fn(&[u8]) -> bool,
        _: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<((), V)>, QueryError> {
        Ok(None)
    }
}

pub(crate) struct PinnedTable {
    table: Table,
    read: TabletRead,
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
        })
    }
}

pub(crate) struct RowCursor<'a> {
    table: &'a Table,
    rows: TabletScan<'a>,
}

impl Cursor for RowCursor<'_> {
    type Error = QueryError;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        self.rows
            .next()
            .transpose()
            .map_err(QueryError::tablet)?
            .map(|(_, row)| self.table.decode(&row.value))
            .transpose()
    }
}

impl StatementReader for Access<'_> {
    type Table = Table;
    type Storage = PinnedTable;
    type Index = ();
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
        Ok(PinnedTable {
            table: table.clone(),
            read,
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
        _: &'a PinnedTable,
        _: &'a (),
        _: &Value,
    ) -> Result<RowCursor<'a>, QueryError> {
        Err(QueryError::Unsupported)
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
            .map_err(QueryError::tablet)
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
            .map_err(QueryError::Transaction)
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
            .map_err(QueryError::Transaction)
    }
}
