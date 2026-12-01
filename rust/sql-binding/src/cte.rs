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

use std::collections::HashSet;

use sql_parser::{query::CommonTable, Node};

use crate::{
    bind_query_block,
    namespace::{defer_host_group_checks, QueryScope},
    ordinary_identifier,
    sources::query_output_column,
    table_name_matches, BindError, BindingCatalog, BoundQuery, Column, QueryContext, QueryUse,
};

pub struct BoundCommonTable<'sql> {
    pub name: &'sql [u8],
    pub query: BoundQuery<'sql>,
    pub column_aliases: Vec<&'sql [u8]>,
    pub(crate) columns: Vec<Column>,
}

#[derive(Clone, Copy)]
pub struct CommonTableRef {
    pub levels: usize,
    pub index: usize,
}

pub(crate) struct CteScope<'scope, 'sql> {
    pub(crate) definitions: &'scope [BoundCommonTable<'sql>],
    pub(crate) parent: Option<&'scope CteScope<'scope, 'sql>>,
}

impl CteScope<'_, '_> {
    pub(crate) fn find(
        &self,
        name: &[u8],
        context: QueryContext<'_>,
    ) -> Option<(CommonTableRef, &[Column])> {
        let mut scope = Some(self);
        let mut levels = 0;
        while let Some(current) = scope {
            if let Some((index, definition)) = current.definitions.iter().enumerate()
                .find(|(_, definition)| table_name_matches(name, definition.name, context))
            {
                return Some((CommonTableRef { levels, index }, &definition.columns));
            }
            scope = current.parent;
            levels += 1;
        }
        None
    }
}

pub(crate) fn bind_common_tables<'sql, C: BindingCatalog>(
    tables: impl ExactSizeIterator<Item = CommonTable<'sql>>,
    frame: QueryScope<'_, 'sql>,
    context: QueryContext<'_>,
    catalog: &C,
) -> Result<Option<Vec<BoundCommonTable<'sql>>>, BindError<C::Error>> {
    let mut definitions: Vec<BoundCommonTable<'sql>> = Vec::with_capacity(tables.len());
    for table in tables {
        let name = table.name.as_text();
        if !ordinary_identifier(name) {
            return Ok(None);
        }
        if definitions.iter().any(|definition| table_name_matches(name, definition.name, context)) {
            return Err(BindError::DuplicateTable(name.to_vec()));
        }
        let visible = CteScope { definitions: &definitions, parent: frame.ctes };
        let ctes = if definitions.is_empty() { frame.ctes } else { Some(&visible) };
        let Some(query) = bind_query_block(
            table.query, frame.original_sql, context, catalog, frame.depth + 1,
            frame.deferred_child_checks, frame.parent, ctes, QueryUse::Select,
        )? else {
            return Ok(None);
        };
        defer_host_group_checks(&query, frame.deferred_child_checks);
        let column_aliases: Vec<_> = table.columns.iter().map(Node::as_text).collect();
        let mut names = HashSet::with_capacity(query.projection.len());
        for alias in &column_aliases {
            if !ordinary_identifier(alias) || alias.len() > 128 {
                return Ok(None);
            }
            if !names.insert(alias.to_vec()) {
                return Err(BindError::DuplicateDerivedColumn(alias.to_vec()));
            }
        }
        if !column_aliases.is_empty() && column_aliases.len() != query.projection.len() {
            return Err(BindError::CommonTableColumnCount);
        }
        let rollup = query.grouping.as_ref().is_some_and(|grouping| grouping.rollup);
        let mut columns = Vec::with_capacity(query.projection.len());
        for (index, output) in query.projection.iter().enumerate() {
            let column_name = column_aliases.get(index).copied().unwrap_or(&output.display_name);
            if !column_name.is_ascii() {
                return Ok(None);
            }
            if column_aliases.is_empty() && !names.insert(column_name.to_ascii_lowercase()) {
                return Err(BindError::DuplicateDerivedColumn(column_name.to_vec()));
            }
            columns.push(query_output_column(output, index, column_name, rollup));
        }
        definitions.push(BoundCommonTable { name, query, column_aliases, columns });
    }
    Ok(Some(definitions))
}
