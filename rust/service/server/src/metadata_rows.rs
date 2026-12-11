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

use std::num::NonZeroUsize;

use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex, Table};
use executor::{
    AnnReader, CandidateLookup, Cursor, ExecContext, FulltextReader, FulltextSource, IndexReader,
    PartitionReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_engine::{ReadCatalog, ReadTable, SelectColumn, TableReference};
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, column::ScalarType};

use crate::rows::NoIndex;
use crate::session::{QueryError, ResultRows};

pub(crate) const fn text_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Varchar,
        nullable,
        precision: 0,
        scale: 0,
        length: 256,
        length_in_characters: true,
        collation: sql_types::column::UTF8MB4_GENERAL_CI,
    }
}

pub(crate) const fn integer_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
        ..text_type(nullable)
    }
}

pub(crate) fn text(value: impl AsRef<[u8]>) -> Value {
    let SqlType::Varchar(kind) = text_type(false)
        .sql_type(CollationCoercibility::Implicit)
        .unwrap()
    else {
        unreachable!();
    };
    Value::Text(value.as_ref().into(), kind.text)
}

pub(crate) fn column(name: &[u8], value: &Value) -> SelectColumn {
    let ty = match value {
        Value::Signed(_) => SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
        Value::Unsigned(_) => SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64)),
        Value::Decimal(value) => SqlType::Decimal(value.exact_type()),
        _ => text_type(false)
            .sql_type(CollationCoercibility::Implicit)
            .unwrap(),
    };
    SelectColumn {
        display_length: None,
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            ty,
            nullable: matches!(value, Value::Null),
        },
        database: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: name.to_vec(),
        original_name: Vec::new(),
    }
}

/// A small metadata result with a fixed schema and statement-local rows.
pub(crate) struct View {
    pub database: &'static [u8],
    pub table: &'static [u8],
    pub fields: &'static [(&'static [u8], ColumnType)],
    pub rows: Vec<Vec<Value>>,
}

impl View {
    pub(crate) fn execute(
        &self,
        plan: &sql_engine::CompiledQuery<RowLayout, ()>,
        parameters: &[Value],
    ) -> Result<ResultRows, QueryError> {
        let mut rows = Vec::new();
        plan.execute(
            parameters,
            self,
            Default::default(),
            Default::default(),
            |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    rows.extend(batch);
                }
                Ok(())
            },
        )?;
        Ok((plan.columns().to_vec(), rows))
    }
}

impl ReadCatalog for View {
    type Metadata = RowLayout;
    type Table = RowLayout;
    type Index = ();
    type Error = QueryError;

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<RowLayout>, sql_engine::StatementError<QueryError>> {
        if !source
            .database
            .is_some_and(|db| db.eq_ignore_ascii_case(self.database))
            || !source.name.eq_ignore_ascii_case(self.table)
        {
            return Err(sql_engine::StatementError::Catalog(
                QueryError::UnknownTable,
            ));
        }
        let columns = self
            .fields
            .iter()
            .enumerate()
            .map(|(slot, &(name, ty))| Column {
                id: slot as u64,
                name: name.to_vec(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !ty.nullable,
                auto_increment: false,
                generated: false,
                ty,
            })
            .collect();
        let layout = self
            .fields
            .iter()
            .map(|&(_, ty)| ColumnDesc {
                ty: ty
                    .sql_type(CollationCoercibility::Implicit)
                    .expect("metadata column type"),
                nullable: ty.nullable,
            })
            .collect();
        Ok(ReadTable {
            handle: RowLayout::new(layout),
            database: self.database.to_vec(),
            name: self.table.to_vec(),
            columns: Table {
                id: 0,
                version: 0,
                has_triggers: false,
                columns,
            },
            slots: (0..self.fields.len() as u64).collect(),
            primary_key: None,
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: false,
        })
    }

    fn authorize_select(&mut self, table: RowLayout) -> Result<RowLayout, QueryError> {
        Ok(table)
    }

    fn require_base_storage(&mut self, _: &RowLayout) -> Result<(), QueryError> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &RowLayout) -> Result<Vec<FulltextIndex>, QueryError> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        _: &RowLayout,
        _: u64,
        _: impl Fn(&[u8]) -> bool,
        _: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<((), V)>, QueryError> {
        Ok(None)
    }
}

pub(crate) struct ViewCursor<'a> {
    rows: std::slice::Iter<'a, Vec<Value>>,
    layout: &'a RowLayout,
}

impl Cursor for ViewCursor<'_> {
    type Error = QueryError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        self.rows
            .next()
            .map(|row| OwnedRow::new(self.layout, row.clone()).map_err(|_| QueryError::InvalidRow))
            .transpose()
    }
}

impl ReadTypes for View {
    type Table = RowLayout;
    type Error = QueryError;
}

impl ScanReader for View {
    type Storage = RowLayout;
    type Cursor<'a>
        = ViewCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, layout: &RowLayout) -> Result<RowLayout, QueryError> {
        Ok(layout.clone())
    }
    fn scan<'a>(
        &'a self,
        layout: &'a RowLayout,
        selection: ScanBounds,
    ) -> Result<ViewCursor<'a>, QueryError> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(QueryError::Unsupported);
        }
        Ok(ViewCursor {
            rows: self.rows.iter(),
            layout,
        })
    }
}

impl IndexReader for View {
    type Index = ();
    const INVALID_ROW: QueryError = QueryError::InvalidRow;

    fn lookup<'a>(
        &'a self,
        _: &'a RowLayout,
        _: &'a (),
        _: &Value,
    ) -> Result<ViewCursor<'a>, QueryError> {
        Err(QueryError::Unsupported)
    }
}

impl AnnReader for View {
    fn ann(
        &self,
        _: &RowLayout,
        _: &AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = QueryError>), QueryError> {
        Err::<(Vec<u64>, NoIndex), _>(QueryError::Unsupported)
    }
}

impl FulltextReader for View {
    fn fulltext<'a>(
        &'a self,
        _: &'a RowLayout,
        _: &FulltextSearch,
        _: row_data::ValueRef<'_>,
        _: ExecContext<'a>,
        _: &mut impl FnMut(usize) -> Result<(), executor::MemoryLimit>,
    ) -> Result<impl FulltextSource<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}

impl PartitionedReader for View {
    const WORKER_UNAVAILABLE: QueryError = QueryError::Unsupported;

    fn layout(layout: &RowLayout) -> &RowLayout {
        layout
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a RowLayout,
    ) -> Result<impl PartitionReader<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}
