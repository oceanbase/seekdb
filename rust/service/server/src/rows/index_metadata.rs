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

use catalog_metadata::{Column, ColumnVisibility};
use engine_runtime::IndexKind;
use row_data::{RowLayout, Value};
use sql_engine::{CompiledQuery, ShowIndexes};
use sql_types::column::ColumnType;

use super::Access;
use crate::metadata_rows::{View, integer_type, text, text_type};
use crate::session::{QueryError, ResultRows};

const FIELDS: [(&[u8], ColumnType); 15] = [
    (b"Table", text_type(false)),
    (b"Non_unique", integer_type(false)),
    (b"Key_name", text_type(false)),
    (b"Seq_in_index", integer_type(false)),
    (b"Column_name", text_type(false)),
    (b"Collation", text_type(true)),
    (b"Cardinality", integer_type(true)),
    (b"Sub_part", text_type(true)),
    (b"Packed", text_type(true)),
    (b"Null", text_type(false)),
    (b"Index_type", text_type(false)),
    (b"Comment", text_type(true)),
    (b"Index_comment", text_type(false)),
    (b"Visible", text_type(false)),
    (b"Expression", text_type(true)),
];

fn view(rows: Vec<Vec<Value>>) -> View {
    View {
        database: ShowIndexes::VIEW_DATABASE.as_bytes(),
        table: ShowIndexes::VIEW_TABLE.as_bytes(),
        fields: &FIELDS,
        rows,
    }
}

pub(crate) fn prepare(
    command: &ShowIndexes<'_>,
    parameters: bool,
) -> Result<CompiledQuery<RowLayout, ()>, QueryError> {
    command
        .prepare(parameters, || Ok(view(Vec::new())))
        .map_err(QueryError::plan)
}

pub(crate) fn show(
    access: &Access<'_>,
    command: &ShowIndexes<'_>,
    parameters: Option<&[Value]>,
) -> Result<ResultRows, QueryError> {
    let name = command.table();
    let table = access.table(name)?;
    let visible =
        |column: &Column| command.extended() || column.visibility == ColumnVisibility::Visible;
    let mut rows = Vec::with_capacity(table.indexes.len() + 1);
    for (position, &slot) in table.primary.columns().iter().enumerate() {
        let primary = &table.columns[slot];
        if visible(primary) {
            rows.push(index_row(name.name, b"PRIMARY", primary, position as i64 + 1, true, b"BTREE"));
        }
    }
    for index in &table.indexes {
        let (unique, kind) = match index.kind {
            IndexKind::Secondary { unique } => (unique, b"BTREE".as_slice()),
            IndexKind::Fulltext { .. } => (false, b"FULLTEXT".as_slice()),
            IndexKind::DocumentMapping => continue,
        };
        for (position, id) in index.columns().enumerate() {
            let column = table.columns.iter().find(|column| column.id == id)
                .ok_or(QueryError::InvalidRow)?;
            if visible(column) {
                rows.push(index_row(name.name, &index.name, column, position as i64 + 1, unique, kind));
            }
        }
    }
    view(rows).execute(
        &prepare(command, parameters.is_some())?,
        parameters.unwrap_or_default(),
    )
}

fn index_row(table: &[u8], index: &[u8], column: &Column, position: i64, unique: bool, kind: &[u8]) -> Vec<Value> {
    vec![
        text(table),
        Value::Signed(i64::from(!unique)),
        text(index),
        Value::Signed(position),
        text(&column.name),
        text("A"),
        Value::Null,
        Value::Null,
        Value::Null,
        text(if column.not_null_for_read { "" } else { "YES" }),
        text(kind),
        text("available"),
        text(""),
        text("YES"),
        Value::Null,
    ]
}
