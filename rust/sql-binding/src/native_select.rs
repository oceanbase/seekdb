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

use sql_parser::{BinaryOperator, LiteralKind, Node, Parsed};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativePointLayout, NativePointColumn};
use crate::native_catalog::{
    Access, CatalogError, Session, Table, name_matches, point_layout, row_columns, unqualified_column_name,
};

pub(crate) struct PointSelect {
    pub table: Table,
    pub column: NativePointColumn,
    pub layout: NativePointLayout,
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

    let query = statement.root().as_query().ok_or(Unsupported)?;
    if !query.has_only_projection_source_filter()
        || statement.parameters() != 1
        || !statement.has_ordinal_parameters()
        || statement.named_parameters()
    {
        return Err(Unsupported);
    }
    let [source] = query.sources() else {
        return Err(Unsupported);
    };
    let source = source.as_named_table().ok_or(Unsupported)?;
    let (BinaryOperator::Equal, left, right) =
        query.filter().and_then(Node::binary_expression).ok_or(Unsupported)?
    else {
        return Err(Unsupported);
    };
    let key_node = match (placeholder(left), placeholder(right)) {
        (true, false) => right,
        (false, true) => left,
        _ => return Err(Unsupported),
    };
    let mut projections = query.projections();
    if projections.len() != 1 {
        return Err(Unsupported);
    }
    let projection = projections.next().ok_or(Unsupported)?;
    let key_name = unqualified_column_name(key_node).ok_or(Unsupported)?;
    let payload_name = unqualified_column_name(projection.expression()).ok_or(Unsupported)?;

    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Select)?;
    let columns = catalog.columns(&table)?;
    let bound_key = lookup(&columns, key_name).ok_or(UnknownColumn)?;
    let bound_payload = lookup(&columns, payload_name).ok_or(UnknownColumn)?;
    let (key, payload) = row_columns(&columns).ok_or(Unsupported)?;
    if !std::ptr::eq(bound_key, key) || !std::ptr::eq(bound_payload, payload) {
        return Err(Unsupported);
    }
    let (database, table_name) = table.names();
    let column = NativePointColumn {
        database: database.to_vec(),
        table: source.alias.map_or(table_name, Node::as_text).to_vec(),
        original_table: table_name.to_vec(),
        name: projection.alias().map_or(payload.name.as_slice(), Node::as_text).to_vec(),
        original_name: payload.name.clone(),
        size: payload.size,
        nullable: payload.nullable,
    };
    Ok(PointSelect { table, column, layout: point_layout(key, payload) })
}

fn placeholder(node: &Node) -> bool {
    node.literal().is_some_and(|literal| literal.kind == LiteralKind::Placeholder)
}

fn lookup<'a>(columns: &'a [NativeColumnDefinition], name: &[u8]) -> Option<&'a NativeColumnDefinition> {
    columns.iter().find(|column| name_matches(false, &column.name, name))
}
