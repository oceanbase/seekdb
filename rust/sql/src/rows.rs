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

use catalog_metadata::FulltextIndex;
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader, StatementWriter,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use executor::plan::{AnnSearch, FulltextSearch};
use values::{Row, RowAccess, ScalarValue};
use types::RowLayout;
use crate::{PinnedTable, RowStore, Table};
use crate::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use std::cell::RefCell;
use std::ops::RangeInclusive;
use engine::{Snapshot, TabletId, Transaction};

use native_catalog::Catalog;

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
) -> error::Result<native_catalog::TableName<'a>> {
    let qualifier = source.database;
    if qualifier.is_some_and(crate::system_view::reserved_schema) {
        return Err(crate::diagnostic::unknown_table());
    }
    Ok(native_catalog::TableName {
        database: std::str::from_utf8(
            qualifier
                .filter(|schema| !schema.eq_ignore_ascii_case(b"public"))
                .unwrap_or(selected),
        )
        .map_err(|_| sql_error::syntax())?,
        table: std::str::from_utf8(source.name).map_err(|_| sql_error::syntax())?,
    })
}

impl Access<'_> {
    pub(crate) fn check_dependencies(
        &self,
        dependencies: &[RelationDependency],
    ) -> error::Result<()> {
        for dependency in dependencies {
            let name = native_catalog::TableName {
                database: &dependency.database,
                table: &dependency.name,
            };
            let table = Catalog::new(self.instance.engine()).find_table(&self.snapshot, name);
            match table {
                Ok(Some(table)) if table.id == dependency.id => {}
                Ok(_) | Err(native_catalog::Error::DatabaseNotFound) => {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED, "cached statement references a changed relation").into());
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn table(&self, source: TableReference<'_>) -> error::Result<Table> {
        let name = table_name(self.database, source)?;
        let table = Catalog::new(self.instance.engine())
            .find_table(&self.snapshot, name)?
            .ok_or_else(|| sql_error::Diagnostic::error(
                sql_error::SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" does not exist", name.table),
            ))?;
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
        Ok(Table::new(name.table, table)?)
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
    ) -> error::Result<WriteTable<Table>> {
        let table = self.table(source)?;
        let columns = table
            .columns()
            .iter()
            .enumerate()
            .map(|(slot, column)| WriteColumn {
                id: column.id,
                logical_type: table.layout().column(slot).unwrap().logical_type.clone(),
                default: table
                    .default_value(slot)
                    .cloned()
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

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> error::Result<ReadTable<Table>> {
        let table = self.table(source)?;
        Ok(ReadTable {
            database: source.database.unwrap_or(self.database).to_vec(),
            name: source.name.to_vec(),
            columns: table.metadata(),
            slots: table.columns().iter().map(|c| c.id).collect(),
            primary_key: Some(table.columns()[0].id),
            ordinary_columns: true,
            fulltext_columns: false,
            handle: table,
        })
    }

    fn authorize_select(&mut self, table: Table) -> error::Result<Table> {
        Ok(table)
    }

    fn require_base_storage(&mut self, _: &Table) -> error::Result<()> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &Table) -> error::Result<Vec<FulltextIndex>> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        table: &Table,
        _: u64,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> error::Result<Option<(TabletId, V)>> {
        Ok(table
            .indexes()
            .iter()
            .filter(|index| allowed(&index.name))
            .find_map(|index| match_column(index.column).map(|value| (index.tablet, value))))
    }
}

fn scan(
    table: &PinnedTable,
    selection: ScanBounds,
) -> error::Result<crate::RowCursor<'_>> {
    let (first, last) = match selection {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    };
    Ok(table.scan(first, last)?)
}

pub(crate) struct QueryCursor<'a>(crate::RowCursor<'a>);

impl Cursor for QueryCursor<'_> {
    type Error = error::Error;

    fn advance(&mut self) -> error::Result<Option<impl RowAccess + '_>> {
        Ok(self.0.advance()?)
    }

    fn advance_into(
        &mut self,
        output: &mut values::ColumnarBatchWriter,
        row_index: usize,
    ) -> error::Result<bool> {
        Ok(self.0.advance_into(output, row_index)?)
    }
}

impl ReadTypes for Access<'_> {
    type Table = Table;
    type Error = error::Error;
}

impl ScanReader for Access<'_> {
    type Storage = PinnedTable;
    type Cursor<'a>
        = QueryCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, table: &Table) -> error::Result<PinnedTable> {
        Ok(self.instance.pin(&self.snapshot, table)?)
    }

    fn prepare_selected(&self, table: &Table, slots: &[usize]) -> error::Result<PinnedTable> {
        Ok(self.instance.pin_selected(&self.snapshot, table, Some(slots))?)
    }

    fn scan<'a>(
        &'a self,
        table: &'a PinnedTable,
        selection: ScanBounds,
    ) -> error::Result<QueryCursor<'a>> {
        Ok(QueryCursor(scan(table, selection)?))
    }
}

impl IndexReader for Access<'_> {
    type Index = TabletId;
    fn invalid_row() -> error::Error { sql_error::invalid_row() }

    fn lookup<'a>(
        &'a self,
        table: &'a PinnedTable,
        index: &'a TabletId,
        value: &ScalarValue,
    ) -> error::Result<QueryCursor<'a>> {
        let values::ScalarValueView::Signed { value, .. } = value.view() else {
            return Err(sql_error::unsupported());
        };
        Ok(QueryCursor(table.lookup(*index, value)?))
    }
}

impl AnnReader for Access<'_> {
    fn ann(
        &self,
        _: &Table,
        _: &AnnSearch,
    ) -> error::Result<(Vec<u64>, impl CandidateLookup<Error = error::Error>)> {
        Err::<(Vec<u64>, NoIndex), _>(sql_error::unsupported())
    }
}

impl FulltextReader for Access<'_> {
    fn fulltext(
        &self,
        _: &Table,
        _: &FulltextSearch,
    ) -> error::Result<impl FulltextSource<Error = error::Error>> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionedReader for Access<'_> {
    fn worker_unavailable() -> error::Error { sql_error::unsupported() }

    fn layout(storage: &PinnedTable) -> &RowLayout {
        storage.table().layout()
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a PinnedTable,
    ) -> error::Result<impl PartitionReader<Error = error::Error> + 'a> {
        Err::<NoIndex, _>(sql_error::unsupported())
    }
}

impl PartitionReader for NoIndex {
    type Error = error::Error;
    fn open(
        &self,
        _: RangeInclusive<i64>,
    ) -> error::Result<impl Cursor<Error = error::Error> + '_> {
        Err::<QueryCursor<'_>, _>(sql_error::unsupported())
    }
}

pub(crate) struct NoIndex;

impl CandidateLookup for NoIndex {
    type Error = error::Error;
    fn lookup(&mut self, _: u64) -> error::Result<Option<ScalarValue>> {
        Err(sql_error::unsupported())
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
    type Error = error::Error;
    fn terms(&self) -> usize {
        0
    }
    fn lookup_document(&mut self, _: DocId) -> error::Result<Option<ScalarValue>> {
        Err(sql_error::unsupported())
    }
    fn rank_error(&self, _: RankError) -> error::Error {
        sql_error::unsupported()
    }
}

pub(crate) struct Writer<'a> {
    pub instance: &'a RowStore,
    pub tx: &'a Transaction,
    pub statement: &'a engine::Statement,
}

impl StatementWriter for Writer<'_> {
    type Storage = PinnedTable;
    type Row<'row> = Row;
    type Error = error::Error;
    fn layout(storage: &PinnedTable) -> &RowLayout {
        storage.table().layout()
    }
    fn column_id(storage: &PinnedTable, slot: usize) -> u64 {
        storage.table().columns()[slot].id
    }

    fn visit(
        &mut self,
        storage: &PinnedTable,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let mut rows = scan(storage, selection)?;
        while let Some(row) = rows.advance()? {
            consume(row)?;
        }
        Ok(())
    }

    fn insert(&mut self, storage: &PinnedTable, row: &[ScalarValue]) -> error::Result<()> {
        self.instance
            .insert(self.tx, self.statement, storage.table(), row)
            .map_err(|error| crate::diagnostic::write_failure(error, storage.table(), row))
    }

    fn delete(&mut self, storage: &PinnedTable, row: &[ScalarValue]) -> error::Result<()> {
        Ok(self
            .instance
            .delete(self.tx, self.statement, storage.table(), row)?)
    }

    fn update(
        &mut self,
        storage: &PinnedTable,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
    ) -> error::Result<()> {
        self.instance
            .update(self.tx, self.statement, storage.table(), before, after, assigned)
            .map_err(|error| crate::diagnostic::write_failure(error, storage.table(), after))
    }
}
