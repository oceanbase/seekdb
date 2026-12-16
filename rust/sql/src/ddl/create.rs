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

use super::{column_error, unique_name};
use crate::TableReference;
use catalog_types::{change::NotNullName, column_history::ColumnDefinition};
use parser::{IndexKind, IndexMethod, Node, TableIndexSource};

pub(crate) struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    elements: &'sql [Node],
}

pub(crate) struct CreateTableElements {
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
    pub primary_name: Option<String>,
    pub not_null: Vec<NotNullName>,
}

use catalog::InlineIndex;

pub(super) fn prepare(node: &Node) -> error::Result<CreateTable<'_>> {
    let ddl = binding::ddl::create_table(node).map_err(|error| match error {
        binding::ddl::CreateTableError::Unsupported => sql_error::unsupported(),
        binding::ddl::CreateTableError::InvalidEngine => sql_error::syntax(),
    })?;
    let syntax = ddl.syntax;
    Ok(CreateTable {
        target: TableReference {
            schema: syntax.name.schema.map(Node::as_text),
            name: syntax.name.table.as_text(),
        },
        if_not_exists: syntax.if_not_exists,
        elements: syntax.elements,
    })
}
impl CreateTable<'_> {
    pub(crate) fn resolve_types(&self, resolver: catalog::Resolver<'_, '_>) -> error::Result<()> {
        for column in self.elements.iter().filter_map(|node| node.as_column_definition()) {
            super::resolve_column_type(resolver, column.data_type)?;
        }
        Ok(())
    }

    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements(&self) -> error::Result<CreateTableElements> {
        let (indexes_syntax, columns): (Vec<_>, Vec<_>) =
            self.elements.iter().partition(|element| {
                matches!(
                    element.table_index_source(),
                    Some(TableIndexSource::Explicit(_))
                )
            });
        let mut constraints = binding::ddl::InlineConstraints::default();
        let columns = binding::ddl::bind_create_columns(columns, true, &mut constraints)
            .map_err(column_error)?;
        let mut primary_name = constraints.primary.map(<[u8]>::to_vec);
        let mut indexes = Vec::<InlineIndex>::new();
        let inline = constraints
            .unique
            .into_iter()
            .map(|(slot, explicit)| InlineIndex {
                name: unique_name(self.target.name, &columns[slot].name, explicit),
                generated: explicit.is_none(),
                slot,
                unique: true,
            });
        let table_indexes = bind_inline_indexes(self.target.name, &indexes_syntax, &columns)?;
        for index in inline.chain(table_indexes) {
            let column = &columns[index.slot];
            if !column.data_type.supports_native_index_key() {
                return Err(sql_error::unsupported());
            }
            // PG merges identical UNIQUE declarations in CREATE TABLE. The
            // primary constraint takes precedence and inherits an explicit name.
            if index.unique && column.key_position != 0 {
                if !index.generated {
                    primary_name.get_or_insert(index.name);
                }
                continue;
            }
            if let Some(existing) = indexes
                .iter_mut()
                .find(|other| index.unique && other.unique && other.slot == index.slot)
            {
                if existing.generated && !index.generated {
                    *existing = index;
                }
                continue;
            }
            indexes.push(index);
        }
        let primary_name = primary_name
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| sql_error::unsupported())?;
        Ok(CreateTableElements {
            columns,
            indexes,
            primary_name,
            not_null: constraints.not_null,
        })
    }
}

fn bind_inline_indexes(
    table: &[u8],
    elements: &[&Node],
    columns: &[ColumnDefinition],
) -> error::Result<Vec<InlineIndex>> {
    use catalog_types::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(sql_error::unsupported());
        };
        let mut keys = index.columns();
        let key = keys.next().ok_or_else(sql_error::unsupported)?;
        if !matches!(index.kind, IndexKind::Normal | IndexKind::Unique)
            || index.method != IndexMethod::Default
            || index.partition.is_some()
            || !index.options.is_empty()
            || keys.len() != 0
            || key.prefix.is_some()
            || key.explicit_direction
        {
            return Err(sql_error::unsupported());
        }
        let column = key.plain_name.ok_or_else(sql_error::unsupported)?;
        let name = match index.name {
            Some(name) if !name.is_empty() && name.len() <= 64 && !name.contains(&0) => {
                name.to_vec()
            }
            None if index.kind == IndexKind::Unique => unique_name(table, column, None),
            _ => return Err(sql_error::unsupported()),
        };
        let slot = columns
            .iter()
            .position(|item| name_matches(true, &item.name, column))
            .ok_or_else(crate::diagnostic::unknown_column)?;
        indexes.push(InlineIndex {
            name,
            generated: index.name.is_none(),
            slot,
            unique: index.kind == IndexKind::Unique,
        });
    }
    Ok(indexes)
}
