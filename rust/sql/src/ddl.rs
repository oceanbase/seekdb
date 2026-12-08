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

use parser::{DatabaseDefinitionSyntax, Node, NodeKind, TableMutationSyntax};

use crate::QueryError;

pub enum DdlStatement<'sql> {
    CreateTable(binding::ddl::CreateTable<'sql>),
    DropTables { relations: &'sql [Node], if_exists: bool },
    CreateIndex(binding::ddl::CreateIndex<'sql>),
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, QueryError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => DdlStatement::CreateTable(
            binding::ddl::create_table(node).map_err(|error| match error {
                binding::ddl::CreateTableError::Unsupported => QueryError::Unsupported,
                binding::ddl::CreateTableError::InvalidEngine => QueryError::Syntax,
            })?,
        ),
        NodeKind::DropTable => {
            let Some(TableMutationSyntax::Drop { relations, view: false, temporary: false, if_exists }) =
                node.table_mutation()
            else {
                return Err(QueryError::Unsupported);
            };
            DdlStatement::DropTables { relations, if_exists }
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
