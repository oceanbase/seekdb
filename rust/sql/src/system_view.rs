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
    AnnReader, CandidateLookup, Cursor, FulltextReader, FulltextSource, IndexReader, PartitionReader,
    PartitionedReader, ReadTypes, ScanBounds, ScanReader,
};
use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_engine::{QuerySource, ReadCatalog, ReadTable, SelectColumn, TableReference};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, IntegerWidth, SqlType};
use variables::{instance::Snapshot, Key};

use crate::rows::NoIndex;
use crate::session::{QueryError, SettingsResult};

const SCHEMA: &[u8] = b"information_schema";
const TABLE: &[u8] = b"instance_settings";
const FIELDS: [&[u8]; 5] = [
    b"name",
    b"current_value",
    b"file_value",
    b"source",
    b"pending_restart",
];

pub(crate) fn text_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Varchar,
        nullable,
        precision: 0,
        scale: 0,
        length: 256,
        length_in_characters: true,
        collation: 45,
    }
}

fn integer_type() -> SqlType {
    SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64))
}

fn field_type(slot: usize) -> ColumnType {
    if slot == FIELDS.len() - 1 {
        ColumnType {
            scalar: ScalarType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
            ..text_type(false)
        }
    } else {
        text_type(slot == 2)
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
        Value::Signed(_) => integer_type(),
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

pub(crate) fn matches(source: TableReference<'_>) -> bool {
    source.database.is_some_and(|db| db.eq_ignore_ascii_case(SCHEMA))
        && source.name.eq_ignore_ascii_case(TABLE)
}

pub(crate) fn select(
    database: &[u8],
    query: QuerySource<'_>,
    snapshot: &Snapshot,
) -> Result<SettingsResult, QueryError> {
    let columns = FIELDS
        .iter()
        .enumerate()
        .map(|(slot, name)| Column {
            id: slot as u64,
            name: name.to_vec(),
            visibility: ColumnVisibility::Visible,
            not_null_for_read: slot != 2,
            auto_increment: false,
            generated: false,
            ty: field_type(slot),
        })
        .collect();
    let rows = Key::all()
        .filter(|key| key.global())
        .map(|key| {
            vec![
                text(key.name()),
                text(snapshot.effective.get(key).to_string()),
                snapshot
                    .file_value(key)
                    .map_or(Value::Null, |value| text(value.to_string())),
                text(snapshot.source(key)),
                Value::Signed(i64::from(snapshot.pending_restart(key))),
            ]
        })
        .collect();
    select_rows(database, query, SCHEMA, TABLE, columns, rows)
}

pub(crate) fn select_rows(
    database: &[u8],
    query: QuerySource<'_>,
    schema: &[u8],
    name: &[u8],
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
) -> Result<SettingsResult, QueryError> {
    let layout = RowLayout::new(
        columns
            .iter()
            .map(|column| {
                Ok(ColumnDesc {
                    ty: column
                        .ty
                        .sql_type(CollationCoercibility::Implicit)
                        .ok_or(QueryError::Unsupported)?,
                    nullable: column.ty.nullable,
                })
            })
            .collect::<Result<Vec<_>, QueryError>>()?,
    );
    let mut view = View {
        schema: schema.to_vec(),
        name: name.to_vec(),
        columns,
        layout,
        rows: Vec::new(),
    };
    let plan =
        sql_engine::prepare_select(database, query, false, || Ok(view.clone())).map_err(QueryError::plan)?;
    view.rows = rows;
    let mut rows = Vec::new();
    plan.execute(
        &[],
        &view,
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

#[derive(Clone)]
struct View {
    schema: Vec<u8>,
    name: Vec<u8>,
    columns: Vec<Column>,
    layout: RowLayout,
    rows: Vec<Vec<Value>>,
}

impl ReadCatalog for View {
    type Metadata = ();
    type Table = ();
    type Index = ();
    type Error = QueryError;

    fn lookup_table(
        &mut self,
        source: TableReference<'_>,
    ) -> Result<ReadTable<()>, sql_engine::StatementError<QueryError>> {
        if source.name != self.name && !(self.schema == SCHEMA && matches(source)) {
            return Err(sql_engine::StatementError::Catalog(QueryError::UnknownTable));
        }
        let columns = self.columns.clone();
        Ok(ReadTable {
            handle: (),
            database: self.schema.clone(),
            name: self.name.clone(),
            columns: Table {
                id: 0,
                version: 0,
                has_triggers: false,
                columns,
            },
            slots: (0..self.columns.len() as u64).collect(),
            primary_key: None,
            ann_indexes: Vec::new(),
            ordinary_columns: true,
            fulltext_columns: false,
        })
    }

    fn authorize_select(&mut self, table: ()) -> Result<(), QueryError> {
        Ok(table)
    }

    fn require_base_storage(&mut self, _: &()) -> Result<(), QueryError> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &()) -> Result<Vec<FulltextIndex>, QueryError> {
        Ok(Vec::new())
    }
    fn find_index<V>(
        &mut self,
        _: &(),
        _: impl Fn(&[u8]) -> bool,
        _: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<((), V)>, QueryError> {
        Ok(None)
    }
}

struct ViewCursor<'a>(std::slice::Iter<'a, Vec<Value>>, &'a RowLayout);

impl Cursor for ViewCursor<'_> {
    type Error = QueryError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        self.0
            .next()
            .map(|row| OwnedRow::new(self.1, row.clone()).map_err(|_| QueryError::InvalidRow))
            .transpose()
    }
}

impl ReadTypes for View {
    type Table = ();
    type Error = QueryError;
}

impl ScanReader for View {
    type Storage = RowLayout;
    type Cursor<'a>
        = ViewCursor<'a>
    where
        Self: 'a;

    fn prepare(&self, _: &()) -> Result<RowLayout, QueryError> {
        Ok(self.layout.clone())
    }
    fn scan<'a>(&'a self, _: &'a RowLayout, selection: ScanBounds) -> Result<ViewCursor<'a>, QueryError> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(QueryError::Unsupported);
        }
        Ok(ViewCursor(self.rows.iter(), &self.layout))
    }
}

impl IndexReader for View {
    type Index = ();
    const INVALID_ROW: QueryError = QueryError::InvalidRow;

    fn lookup<'a>(&'a self, _: &'a RowLayout, _: &'a (), _: &Value) -> Result<ViewCursor<'a>, QueryError> {
        Err(QueryError::Unsupported)
    }
}

impl AnnReader for View {
    fn ann(
        &self,
        _: &(),
        _: &AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = QueryError>), QueryError> {
        Err::<(Vec<u64>, NoIndex), _>(QueryError::Unsupported)
    }
}

impl FulltextReader for View {
    fn fulltext(
        &self,
        _: &(),
        _: &FulltextSearch,
    ) -> Result<impl FulltextSource<Error = QueryError>, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}

impl PartitionedReader for View {
    const WORKER_UNAVAILABLE: QueryError = QueryError::Unsupported;

    fn layout(storage: &RowLayout) -> &RowLayout {
        storage
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a RowLayout,
    ) -> Result<impl PartitionReader<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}
