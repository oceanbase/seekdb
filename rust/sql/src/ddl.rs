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

use parser::{DatabaseDefinitionSyntax, IndexKind, IndexMethod, Node, NodeKind, TableIndexSource};

pub use binding::ddl::{Column as DdlColumn, ColumnKind as DdlColumnKind, CreateIndex};

use crate::{QueryError, TableReference};

pub enum DdlStatement<'sql> {
    CreateTable(CreateTable<'sql>),
    CreateIndex(CreateIndex<'sql>),
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, QueryError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => {
            let ddl = binding::ddl::create_table(node).ok_or(QueryError::Unsupported)?;
            DdlStatement::CreateTable(CreateTable {
                target: TableReference {
                    database: ddl.name.database.map(Node::as_text),
                    name: ddl.name.table.as_text(),
                },
                if_not_exists: ddl.if_not_exists,
                elements: ddl.elements,
            })
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or(QueryError::Unsupported)?,
        ),
        NodeKind::CreateDatabase => {
            let Some(DatabaseDefinitionSyntax::Create { name, if_not_exists, options }) =
                node.database_definition()
            else {
                return Err(QueryError::Unsupported);
            };
            if !options.is_empty() {
                return Err(QueryError::Unsupported);
            }
            DdlStatement::CreateDatabase { name, if_not_exists }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    elements: &'sql [Node],
}

pub struct CreateTableElements {
    pub columns: Vec<DdlColumn>,
    pub indexes: Vec<InlineIndex>,
}

pub struct InlineIndex {
    pub name: Vec<u8>,
    pub slot: usize,
}

impl CreateTable<'_> {
    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements<E>(&self) -> Result<CreateTableElements, QueryError<E>> {
        let (indexes, columns): (Vec<_>, Vec<_>) = self.elements.iter()
            .partition(|element| matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        let columns = binding::ddl::bind_column_elements(columns).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => QueryError::Unsupported,
            binding::ddl::ColumnError::UnknownColumn => QueryError::UnknownColumn,
        })?;
        let indexes = bind_inline_indexes(&indexes, &columns)?;
        Ok(CreateTableElements { columns, indexes })
    }
}

fn bind_inline_indexes<E>(elements: &[&Node], columns: &[DdlColumn]) -> Result<Vec<InlineIndex>, QueryError<E>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(QueryError::Unsupported);
        };
        let name = index.name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or(QueryError::Unsupported)?;
        let mut keys = index.columns();
        let key = keys.next().ok_or(QueryError::Unsupported)?;
        if index.kind != IndexKind::Normal || index.method != IndexMethod::Default
            || index.partition.is_some() || !index.options.is_empty() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction
        {
            return Err(QueryError::Unsupported);
        }
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(QueryError::DuplicateIndex);
        }
        let column = key.plain_name.ok_or(QueryError::Unsupported)?;
        let slot = columns.iter().position(|item| name_matches(false, &item.name, column))
            .ok_or(QueryError::UnknownColumn)?;
        if columns[slot].key {
            return Err(QueryError::Unsupported);
        }
        indexes.push(InlineIndex { name: name.to_vec(), slot });
    }
    Ok(indexes)
}
