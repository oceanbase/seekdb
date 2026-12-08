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

use parser::{Node, Parsed};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType, NativeRowLayout, NativePointColumn, NativeTextColumn};
use crate::native_catalog::{
    Access, Session, Table, name_matches, storage_column,
};

pub(crate) struct PointSelect {
    pub plan: physical_plan::PreparedPoint<Table>,
    column: NativePointColumn,
    kind: NativeColumnType,
    pub layout: NativeRowLayout,
}

impl PointSelect {
    pub(crate) fn wire_column(&self) -> NativeTextColumn {
        NativeTextColumn { kind: self.kind, field: self.column.clone(), is_unsigned: false }
    }
}

pub(crate) fn bind_point_select(
    session: &Session, statement: &Parsed,
) -> Result<PointSelect, super::QueryError> {
    use sql::QueryError::{UnknownColumn, Unsupported};

    let (plan, (column, kind, layout)) = sql::prepare_point(statement, |shape| -> Result<_, super::QueryError> {
        let source = shape.source;
        let mut catalog = session.catalog()?;
        let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Select)?;
        let mut columns = catalog.columns(&table)?;
        columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
        let bound_key = lookup(&columns, shape.key).ok_or(UnknownColumn)?;
        let bound_payload = lookup(&columns, shape.payload).ok_or(UnknownColumn)?;
        let (key, payload) = (bound_key, bound_payload);
        if key.key_position != 1 || payload.key_position != 0
            || columns.iter().filter(|column| column.key_position != 0).count() != 1
            || !matches!(key.data_type, NativeColumnType::Signed32 | NativeColumnType::Signed64)
            || !(payload.data_type == NativeColumnType::Varbinary || payload.data_type.is_utf8mb4())
            || columns.iter().any(|column| !column.visible || column.generated)
        {
            return Err(Unsupported);
        }
        let (database, table_name) = table.names();
        let column = NativePointColumn {
            database: database.to_vec(),
            table: source.alias.map_or(table_name, Node::as_text).to_vec(),
            original_table: table_name.to_vec(),
            name: shape.alias.map_or(payload.name.as_slice(), Node::as_text).to_vec(),
            original_name: payload.name.clone(),
            size: if payload.data_type.is_utf8mb4() { payload.size.saturating_mul(4) } else { payload.size },
            nullable: payload.nullable,
        };
        let payload_slot = columns.iter().position(|candidate| candidate.id == payload.id)
            .ok_or(Unsupported)?;
        let layout = NativeRowLayout {
            columns: columns.iter().map(storage_column).collect(),
            key_columns: 1,
        };
        let output = crate::native_transaction::storage::logical_layout(&layout.columns)
            .and_then(|row| row.column(payload_slot).copied())
            .ok_or(Unsupported)?;
        Ok((table, payload_slot, output, (column, payload.data_type, layout)))
    })?;
    Ok(PointSelect { plan, column, kind, layout })
}

fn lookup<'a>(columns: &'a [NativeColumnDefinition], name: &[u8]) -> Option<&'a NativeColumnDefinition> {
    columns.iter().find(|column| name_matches(false, &column.name, name))
}
