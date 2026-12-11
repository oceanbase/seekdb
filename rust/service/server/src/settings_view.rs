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

use row_data::Value;
use sql_engine::{QuerySource, TableReference};
use sql_types::column::ColumnType;
use variables::{instance::Snapshot, Key};

use crate::metadata_rows::{integer_type, text, text_type, View};
use crate::session::{QueryError, ResultRows};

const SCHEMA: &[u8] = b"information_schema";
const TABLE: &[u8] = b"instance_settings";
const FIELDS: [(&[u8], ColumnType); 5] = [
    (b"name", text_type(false)),
    (b"current_value", text_type(false)),
    (b"file_value", text_type(true)),
    (b"source", text_type(false)),
    (b"pending_restart", integer_type(false)),
];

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
) -> Result<ResultRows, QueryError> {
    let empty_view = || View {
        database: SCHEMA,
        table: TABLE,
        fields: &FIELDS,
        rows: Vec::new(),
    };
    let plan = sql_engine::prepare_select(database, query, false, || Ok(empty_view()))
        .map_err(QueryError::plan)?;
    let rows = Key::all()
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
        .collect();
    View { rows, ..empty_view() }.execute(&plan, &[])
}
