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

//! Binding for a single prepared primary-key equality.

use sql_parser::{Node, Parsed};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeRowLayout, NativePointColumn};
use crate::native_catalog::{
    Access, CatalogError, Session, Table, name_matches, point_layout, row_columns,
};

pub(crate) struct PointSelect {
    pub plan: physical_plan::PreparedPoint<Table>,
    pub column: NativePointColumn,
    pub layout: NativeRowLayout,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PointBindError {
    Catalog(CatalogError),
    Unsupported,
    UnknownColumn,
}

impl From<CatalogError> for PointBindError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

pub(crate) fn bind_point_select(
    session: &Session, statement: &Parsed,
) -> Result<PointSelect, PointBindError> {
    use PointBindError::{UnknownColumn, Unsupported};

    let shape = sql_binding::prepared_point(statement).ok_or(Unsupported)?;
    let source = shape.source;
    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Select)?;
    let columns = catalog.columns(&table)?;
    let bound_key = lookup(&columns, shape.key).ok_or(UnknownColumn)?;
    let bound_payload = lookup(&columns, shape.payload).ok_or(UnknownColumn)?;
    let (key, payload) = row_columns(&columns).ok_or(Unsupported)?;
    if !std::ptr::eq(bound_key, key) || !std::ptr::eq(bound_payload, payload) {
        return Err(Unsupported);
    }
    let (database, table_name) = table.names();
    let column = NativePointColumn {
        database: database.to_vec(),
        table: source.alias.map_or(table_name, Node::as_text).to_vec(),
        original_table: table_name.to_vec(),
        name: shape.alias.map_or(payload.name.as_slice(), Node::as_text).to_vec(),
        original_name: payload.name.clone(),
        size: payload.size,
        nullable: payload.nullable,
    };
    let layout = point_layout(key, payload);
    let output = crate::native_transaction::storage::logical_layout(&layout.columns)
        .and_then(|row| row.column(1).copied())
        .ok_or(Unsupported)?;
    let plan = sql_codegen::prepare_point(table, 1, output).map_err(|_| Unsupported)?;
    Ok(PointSelect { plan, column, layout })
}

fn lookup<'a>(columns: &'a [NativeColumnDefinition], name: &[u8]) -> Option<&'a NativeColumnDefinition> {
    columns.iter().find(|column| name_matches(false, &column.name, name))
}

pub(crate) struct BinaryPointEncoder;

impl sql_executor::RowEncoder for BinaryPointEncoder {
    type Output = crate::native_bridge::ffi::NativePointRow;
    type Error = crate::native_transaction::ExecutionError;

    fn encode(
        &mut self,
        _: &row_data::RowLayout,
        mut values: impl Iterator<Item = Result<row_data::Value, sql_scalar::Error>>,
    ) -> Result<Self::Output, Self::Error> {
        use crate::native_transaction::ExecutionError::InvalidHandle;
        let value = values.next().ok_or(InvalidHandle)??;
        match value {
            row_data::Value::Null => Ok(Self::Output {
                found: true, is_null: true, payload: Vec::new(),
            }),
            row_data::Value::Binary(payload) => Ok(Self::Output {
                found: true, is_null: false, payload: payload.to_vec(),
            }),
            _ => Err(InvalidHandle),
        }
    }
}
