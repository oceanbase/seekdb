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

use sql_types::TextCollation;
use catalog_metadata::native_table::VersionedColumns;
use catalog_metadata::FulltextIndex;
use executor::{
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader, StatementWriter,
};
use fulltext::{
    bm25::{CorpusStats, DocumentCount},
    ranker::{DocId, Error as RankError, Posting, Source, Start},
};
use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{OwnedRow, Row, RowLayout, Value};
use row_store::{PinnedTable, RowStore, Table};
use sql_engine::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use std::cell::RefCell;
use std::ops::RangeInclusive;
use transaction::{Snapshot, TabletId, Transaction};

use crate::session::QueryError;
use native_catalog::Catalog;

impl From<row_store::Error> for QueryError {
    fn from(error: row_store::Error) -> Self {
        match error {
            row_store::Error::Unsupported => Self::Unsupported,
            row_store::Error::InvalidRow => Self::InvalidRow,
            row_store::Error::RowTooLarge => Self::RowTooLarge,
            row_store::Error::Tablet(error) => Self::tablet(error),
            row_store::Error::Transaction(error) => Self::Transaction(error),
            row_store::Error::RowConflict(release) => Self::RowConflict(release),
        }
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
        database: std::str::from_utf8(
            qualifier
                .filter(|schema| !schema.eq_ignore_ascii_case(b"public"))
                .unwrap_or(selected),
        )
        .map_err(|_| QueryError::Syntax)?,
        table: std::str::from_utf8(source.name).map_err(|_| QueryError::Syntax)?,
    })
}

pub(crate) fn database_collation(options: native_catalog::DatabaseOptions) -> Result<TextCollation, QueryError> {
    match options.collation_id {
        Some(id) => TextCollation::from_catalog_id(id).ok_or(QueryError::InvalidRow),
        None => Ok(TextCollation::DEFAULT),
    }
}

pub(crate) fn table_columns(
    definition: &[u8],
    options: native_catalog::DatabaseOptions,
) -> Result<VersionedColumns, QueryError> {
    if let Some(columns) = VersionedColumns::decode(definition).map_err(|_| QueryError::InvalidRow)? {
        return Ok(columns);
    }

    // Instances created before typed definitions stored their CREATE TABLE SQL.
    let parsed = sql_engine::parse_statement(
        definition,
        sql_engine::StackBounds {
            low: 0,
            high: usize::MAX,
        },
        Default::default(),
    )
    .map_err(|_| QueryError::Unsupported)?;
    let sql_engine::Statement::Ddl(sql_engine::DdlStatement::CreateTable(create)) = parsed
        .classify::<()>()
        .map_err(|_| QueryError::InvalidRow)?
    else {
        return Err(QueryError::InvalidRow);
    };
    let elements = create
        .bind_elements_with_default::<()>(true, database_collation(options)?)
        .map_err(|_| QueryError::InvalidRow)?;
    Ok(VersionedColumns {
        default_collation: elements.default_collation,
        ..VersionedColumns::initial(elements.columns)
    })
}

impl Access<'_> {
    pub(crate) fn check_dependencies(
        &self,
        dependencies: &[RelationDependency],
    ) -> Result<(), QueryError> {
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
        let (table, options) = Catalog::new(self.instance)
            .find_table_with_options(&self.snapshot, name)
            .map_err(QueryError::catalog)?;
        let table = table.ok_or(QueryError::UnknownTable)?;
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
        let schema = table_columns(&table.definition, options)?;
        Ok(Table::new(table, schema)?)
    }

    pub(crate) fn write_table(
        &self,
        source: TableReference<'_>,
    ) -> Result<WriteTable<Table>, QueryError> {
        let table = self.table(source)?;
        let columns = table
            .columns()
            .iter()
            .enumerate()
            .map(|(slot, column)| WriteColumn {
                id: column.id,
                ty: table.layout().column(slot).unwrap().ty,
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
            slots: table.columns().iter().map(|c| c.id).collect(),
            primary_key: Some(table.columns()[0].id),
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
            .indexes()
            .iter()
            .filter(|index| allowed(&index.name))
            .find_map(|index| match_column(index.column).map(|value| (index.tablet, value))))
    }
}

fn scan(
    table: &PinnedTable,
    selection: ScanBounds,
) -> Result<row_store::RowCursor<'_>, QueryError> {
    let (first, last) = match selection {
        ScanBounds::Full => (None, None),
        ScanBounds::PrimaryKey(key) => (Some(key), Some(key)),
        ScanBounds::PrimaryRange { first, last } => (Some(first), Some(last)),
    };
    Ok(table.scan(first, last)?)
}

pub(crate) struct QueryCursor<'a>(row_store::RowCursor<'a>);

impl Cursor for QueryCursor<'_> {
    type Error = QueryError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        Ok(self.0.advance()?)
    }
}

impl ReadTypes for Access<'_> {
    type Table = Table;
    type Error = QueryError;
}

impl ScanReader for Access<'_> {
    type Storage = PinnedTable;
    type Cursor<'a>
        = QueryCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, table: &Table) -> Result<PinnedTable, QueryError> {
        Ok(self.instance.pin(&self.snapshot, table)?)
    }

    fn prepare_selected(&self, table: &Table, slots: &[usize]) -> Result<PinnedTable, QueryError> {
        Ok(self.instance.pin_selected(&self.snapshot, table, Some(slots))?)
    }

    fn scan<'a>(
        &'a self,
        table: &'a PinnedTable,
        selection: ScanBounds,
    ) -> Result<QueryCursor<'a>, QueryError> {
        Ok(QueryCursor(scan(table, selection)?))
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
    ) -> Result<QueryCursor<'a>, QueryError> {
        let Value::Signed(value) = value else {
            return Err(QueryError::Unsupported);
        };
        Ok(QueryCursor(table.lookup(*index, *value)?))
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
        storage.table().layout()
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
        Err::<QueryCursor<'_>, _>(QueryError::Unsupported)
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

impl StatementWriter for Writer<'_> {
    type Storage = PinnedTable;
    type Row<'row> = OwnedRow<'row>;
    type Error = QueryError;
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
        mut consume: impl FnMut(Self::Row<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut rows = scan(storage, selection)?;
        while let Some(row) = rows.advance()? {
            consume(row)?;
        }
        Ok(())
    }

    fn insert(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        Ok(self
            .instance
            .insert(self.tx, self.statement, storage.table(), row)?)
    }

    fn delete(&mut self, storage: &PinnedTable, row: &[Value]) -> Result<(), QueryError> {
        Ok(self
            .instance
            .delete(self.tx, self.statement, storage.table(), row)?)
    }

    fn update(
        &mut self,
        storage: &PinnedTable,
        before: &[Value],
        after: &[Value],
        assigned: &[u64],
    ) -> Result<(), QueryError> {
        Ok(self
            .instance
            .update(self.tx, self.statement, storage.table(), before, after, assigned)?)
    }
}
