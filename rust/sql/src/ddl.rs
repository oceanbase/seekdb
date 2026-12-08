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

use parser::{CreateTableSyntax, DatabaseDefinitionSyntax, Node, NodeKind, TableIndexSource};

pub use binding::ddl::{Column as DdlColumn, ColumnKind as DdlColumnKind, CreateIndex};

use crate::QueryError;

pub enum DdlStatement<'sql> {
    CreateTable(CreateTableSyntax<'sql>),
    CreateIndex(CreateIndex<'sql>),
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, QueryError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => DdlStatement::CreateTable(
            binding::ddl::create_table(node).ok_or(QueryError::Unsupported)?,
        ),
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

pub struct CreateTableElements<'sql> {
    pub columns: Vec<DdlColumn>,
    pub indexes: Vec<&'sql Node>,
}

/// Bind column declarations after the caller has authorized the target.
pub fn bind_create_table_elements<'sql, E>(
    elements: &'sql [Node],
) -> Result<CreateTableElements<'sql>, QueryError<E>> {
    let (indexes, columns): (Vec<_>, Vec<_>) = elements.iter()
        .partition(|element| matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
    let columns = binding::ddl::bind_column_elements(columns).map_err(|error| match error {
        binding::ddl::ColumnError::Unsupported => QueryError::Unsupported,
        binding::ddl::ColumnError::UnknownColumn => QueryError::UnknownColumn,
    })?;
    Ok(CreateTableElements { columns, indexes })
}
