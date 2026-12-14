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

use parser::{AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterTableOptionSyntax, DatabaseDefinitionSyntax, IndexKind, IndexMethod, Node, NodeKind, TableIndexSource, TableMutationSyntax, TableNameSyntax};

pub use binding::ddl::CreateIndex;
use catalog_metadata::column_history::ColumnDefinition;

use charset::TextCollation;

use crate::TableReference;

pub enum DdlStatement<'sql> {
    CreateTable(CreateTable<'sql>),
    RenameTable { from: TableReference<'sql>, to: TableReference<'sql> },
    AlterColumn { table: TableReference<'sql>, change: ColumnChange<'sql> },
    DropTables { relations: Vec<TableReference<'sql>>, if_exists: bool },
    CreateIndex(CreateIndex<'sql>),
    DropIndex { table: TableReference<'sql>, name: &'sql [u8] },
    CreateDatabase { name: &'sql [u8], if_not_exists: bool, collation: TextCollation },
    DropDatabase { name: &'sql [u8], if_exists: bool },
}

pub enum ColumnChange<'sql> {
    Add(AddedColumn<'sql>),
    Drop(&'sql [u8]),
}

/// Validate the declaration before DDL commits the active transaction. A table
/// with a different default needs its own binding for implicit text columns.
pub struct AddedColumn<'sql> {
    definition: &'sql Node,
    column: ColumnDefinition,
}

impl AddedColumn<'_> {
    pub fn name(&self) -> &[u8] {
        &self.column.name
    }

    pub fn bind(self, default: TextCollation) -> error::Result<ColumnDefinition> {
        if default == TextCollation::DEFAULT {
            return Ok(self.column);
        }
        binding::ddl::bind_added_column(self.definition, default).map_err(|_| sql_error::unsupported())
    }
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl(node: &Node) -> error::Result<Option<DdlStatement<'_>>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => {
            let ddl = binding::ddl::create_table(node).map_err(|error| match error {
                binding::ddl::CreateTableError::Unsupported => sql_error::unsupported(),
                binding::ddl::CreateTableError::InvalidEngine => sql_error::syntax(),
            })?;
            let syntax = ddl.syntax;
            DdlStatement::CreateTable(CreateTable {
                target: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                if_not_exists: syntax.if_not_exists,
                collation: ddl.collation,
                elements: syntax.elements,
            })
        }
        NodeKind::AlterTable => {
            let alter = node.alter_table().ok_or_else(sql_error::unsupported)?;
            let [action] = alter.actions else {
                return Err(sql_error::unsupported());
            };
            if !alter.hints.is_empty() {
                return Err(sql_error::unsupported());
            }
            let database = alter.name.database.map(Node::as_text);
            let table = TableReference { database, name: alter.name.table.as_text() };
            if let Some(AlterTableOptionSyntax::Rename(to)) = action.alter_table_option() {
                if to.database.is_some() {
                    return Err(sql_error::unsupported());
                }
                DdlStatement::RenameTable {
                    from: table,
                    to: TableReference { database, name: to.table.as_text() },
                }
            } else if let Some(AlterColumnDeclarationSyntax::Add {
                definitions: [definition], json_storage: None,
            }) = action.alter_column_declarations() {
                let column = binding::ddl::bind_added_column(definition, TextCollation::DEFAULT)
                    .map_err(|_| sql_error::unsupported())?;
                DdlStatement::AlterColumn { table, change: ColumnChange::Add(AddedColumn { definition, column }) }
            } else if let Some(AlterColumnMutationSyntax::Drop { column, cascade: false }) = action.alter_column_mutation() {
                let [name] = parser::name_parts(column) else {
                    return Err(sql_error::unsupported());
                };
                DdlStatement::AlterColumn { table, change: ColumnChange::Drop(name.as_text()) }
            } else {
                return Err(sql_error::unsupported());
            }
        }
        NodeKind::DropTable => {
            let Some(TableMutationSyntax::Drop { relations, view: false, temporary: false, if_exists }) =
                node.table_mutation()
            else {
                return Err(sql_error::unsupported());
            };
            let relations = relations.iter().map(|relation| {
                let name = TableNameSyntax::from_relation(relation);
                TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() }
            }).collect();
            DdlStatement::DropTables { relations, if_exists }
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or_else(sql_error::unsupported)?,
        ),
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    database: syntax.table.database.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateDatabase => {
            let Some(definition @ DatabaseDefinitionSyntax::Create { name, if_not_exists, .. }) =
                node.database_definition()
            else {
                return Err(sql_error::unsupported());
            };
            let collation = binding::ddl::default_text_collation(definition.options())
                .map_err(|_| sql_error::unsupported())?.unwrap_or(TextCollation::DEFAULT);
            DdlStatement::CreateDatabase { name, if_not_exists, collation }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropDatabase { name: syntax.name, if_exists: syntax.if_exists }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    elements: &'sql [Node],
    collation: Option<TextCollation>,
}

pub struct CreateTableElements {
    pub default_collation: TextCollation,
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
}

pub struct InlineIndex {
    pub name: Vec<u8>,
}

impl CreateTable<'_> {
    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements_for_storage(&self, allow_lobs: bool) -> error::Result<CreateTableElements> {
        self.bind_elements_with_default(allow_lobs, TextCollation::DEFAULT)
    }

    pub fn bind_elements_with_default(&self, allow_lobs: bool, database_collation: TextCollation)
        -> error::Result<CreateTableElements>
    {
        let (indexes, columns): (Vec<_>, Vec<_>) = self.elements.iter()
            .partition(|element| matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        let default_collation = self.collation.unwrap_or(database_collation);
        let columns = binding::ddl::bind_columns_with_default(columns, allow_lobs, default_collation).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => sql_error::unsupported(),
            binding::ddl::ColumnError::UnknownColumn => sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_COLUMN, "column does not exist").into(),
        })?;
        let indexes = bind_inline_indexes(&indexes, &columns)?;
        Ok(CreateTableElements { default_collation, columns, indexes })
    }
}

fn bind_inline_indexes(elements: &[&Node], columns: &[ColumnDefinition]) -> error::Result<Vec<InlineIndex>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(sql_error::unsupported());
        };
        let name = index.name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or_else(sql_error::unsupported)?;
        let mut keys = index.columns();
        let key = keys.next().ok_or_else(sql_error::unsupported)?;
        if index.kind != IndexKind::Normal || index.method != IndexMethod::Default
            || index.partition.is_some() || !index.options.is_empty() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction
        {
            return Err(sql_error::unsupported());
        }
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DUPLICATE_TABLE, "index already exists").into());
        }
        let column = key.plain_name.ok_or_else(sql_error::unsupported)?;
        let slot = columns.iter().position(|item| name_matches(false, &item.name, column))
            .ok_or_else(|| sql_error::undefined_column(column))?;
        if columns[slot].key_position != 0 || !columns[slot].data_type.supports_native_index_key() {
            return Err(sql_error::unsupported());
        }
        indexes.push(InlineIndex { name: name.to_vec() });
    }
    Ok(indexes)
}
