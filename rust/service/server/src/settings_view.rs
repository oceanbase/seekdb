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
use std::sync::LazyLock;

use catalog_metadata::{Column, ColumnType, ColumnVisibility, FulltextIndex, Table};
use variables::{instance::Snapshot, Key};
use executor::{CandidateLookup, Cursor, ExecContext, FulltextSource, PartitionReader, AnnReader, FulltextReader, IndexReader, PartitionedReader, ReadTypes, ScanBounds, ScanReader};
use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{ColumnDesc, OwnedRow, Row, RowLayout, Value};
use sql_engine::{QuerySource, ReadCatalog, ReadTable, SelectColumn, TableReference};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, IntegerWidth, SqlType};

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

fn text_type(nullable: bool) -> ColumnType {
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
    source
        .database
        .is_some_and(|db| db.eq_ignore_ascii_case(SCHEMA))
        && source.name.eq_ignore_ascii_case(TABLE)
}

pub(crate) fn select(
    database: &[u8],
    query: QuerySource<'_>,
    snapshot: &Snapshot,
) -> Result<SettingsResult, QueryError> {
    let plan = sql_engine::prepare_select(database, query, false, || Ok(View { rows: Vec::new() }))
        .map_err(QueryError::plan)?;
    let view = View {
        rows: Key::all()
            .filter(|key| key.global())
            .map(|key| {
                vec![
                    text(key.name()),
                    text(snapshot.effective.get(key).to_string()),
                    snapshot.file_value(key).map_or(Value::Null, |value| text(value.to_string())),
                    text(snapshot.source(key)),
                    Value::Signed(i64::from(snapshot.pending_restart(key))),
                ]
            })
            .collect(),
    };
    let mut rows = Vec::new();
    plan.execute(&[], &view, Default::default(), Default::default(), |mut batches| {
        while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
            rows.extend(batch);
        }
        Ok(())
    })?;
    Ok((plan.columns().to_vec(), rows))
}

struct View {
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
        if !matches(source) {
            return Err(sql_engine::StatementError::Catalog(QueryError::UnknownTable));
        }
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
        Ok(ReadTable {
            handle: (),
            database: SCHEMA.to_vec(),
            name: TABLE.to_vec(),
            columns: Table {
                id: 0,
                version: 0,
                has_triggers: false,
                columns,
            },
            slots: (0..FIELDS.len() as u64).collect(),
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
        _: u64,
        _: impl Fn(&[u8]) -> bool,
        _: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<((), V)>, QueryError> {
        Ok(None)
    }
}

struct ViewCursor<'a>(std::slice::Iter<'a, Vec<Value>>);

impl Cursor for ViewCursor<'_> {
    type Error = QueryError;

    fn advance(&mut self) -> Result<Option<impl Row + '_>, QueryError> {
        self.0
            .next()
            .map(|row| OwnedRow::new(&LAYOUT, row.clone()).map_err(|_| QueryError::InvalidRow))
            .transpose()
    }
}

static LAYOUT: LazyLock<RowLayout> = LazyLock::new(|| {
    RowLayout::new(
        (0..FIELDS.len())
            .map(|slot| {
                let column = field_type(slot);
                ColumnDesc {
                    ty: column.sql_type(CollationCoercibility::Implicit).unwrap(),
                    nullable: column.nullable,
                }
            })
            .collect(),
    )
});

impl ReadTypes for View {
    type Table = ();
    type Error = QueryError;
}

impl ScanReader for View {
    type Storage = ();
    type Cursor<'a> = ViewCursor<'a> where Self: 'a;

    fn prepare(&self, _: &()) -> Result<(), QueryError> {
        Ok(())
    }
    fn scan<'a>(
        &'a self,
        _: &'a (),
        selection: ScanBounds,
    ) -> Result<ViewCursor<'a>, QueryError> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(QueryError::Unsupported);
        }
        Ok(ViewCursor(self.rows.iter()))
    }
 }

impl IndexReader for View {
    type Index = ();
    const INVALID_ROW: QueryError = QueryError::InvalidRow;

    fn lookup<'a>(&'a self, _: &'a (), _: &'a (), _: &Value) -> Result<ViewCursor<'a>, QueryError> {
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
    fn fulltext<'a>(
        &'a self,
        _: &'a (),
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

    fn layout(_: &()) -> &RowLayout {
        &LAYOUT
    }
    fn snapshot<'a>(
        &'a self,
        _: &'a (),
    ) -> Result<impl PartitionReader<Error = QueryError> + 'a, QueryError> {
        Err::<NoIndex, _>(QueryError::Unsupported)
    }
}
