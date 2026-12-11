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
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};

use crate::{StatementError, TableReference};

pub enum DdlStatement<'sql> {
    CreateTable(CreateTable<'sql>),
    AlterColumnType {
        table: TableReference<'sql>,
        column: &'sql [u8],
        data_type: &'sql Node,
    },
    DropTables { relations: Vec<TableReference<'sql>>, if_exists: bool },
    CreateIndex(CreateIndex<'sql>),
    DropIndex { table: TableReference<'sql>, name: &'sql [u8] },
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
    DropDatabase { name: &'sql [u8], if_exists: bool },
}

pub enum ColumnChange<'sql> {
    Add(ColumnDefinition),
    Drop(&'sql [u8]),
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, StatementError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateTable => {
            let ddl = binding::ddl::create_table(node).map_err(|error| match error {
                binding::ddl::CreateTableError::Unsupported => StatementError::Unsupported,
                binding::ddl::CreateTableError::InvalidEngine => StatementError::Syntax,
            })?;
            let syntax = ddl.syntax;
            DdlStatement::CreateTable(CreateTable {
                target: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                if_not_exists: syntax.if_not_exists,
                temporary: syntax.temporary,
                unlogged: syntax.unlogged,
                ignored_engines: ddl.ignored_engines,
                elements: syntax.elements,
                partition: syntax.partition,
                query: syntax.query,
            })
        }
        NodeKind::AlterTable => {
            let syntax = node.alter_table().ok_or(StatementError::Unsupported)?;
            let [action] = syntax.actions else { return Err(StatementError::Unsupported); };
            if !action.is_postgres_column_type_change() {
                return Err(StatementError::Unsupported);
            }
            let Some(parser::AlterColumnDeclarationSyntax::Modify([definition])) =
                action.alter_column_declarations()
            else {
                return Err(StatementError::Unsupported);
            };
            let column = definition.as_column_definition().ok_or(StatementError::Unsupported)?;
            let [name] = parser::name_parts(column.name) else { return Err(StatementError::Unsupported); };
            DdlStatement::AlterColumnType {
                table: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                column: name.as_text(),
                data_type: column.data_type,
            }
        }
        NodeKind::DropTable => {
            let Some(TableMutationSyntax::Drop { relations, view: false, temporary: false, if_exists }) =
                node.table_mutation()
            else {
                return Err(StatementError::Unsupported);
            };
            let relations = relations.iter().map(|relation| {
                let name = TableNameSyntax::from_relation(relation);
                TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() }
            }).collect();
            DdlStatement::DropTables { relations, if_exists }
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or(StatementError::Unsupported)?,
        ),
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    database: syntax.table.database.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateDatabase => {
            let Some(DatabaseDefinitionSyntax::Create { name, if_not_exists, options }) =
                node.database_definition()
            else {
                return Err(StatementError::Unsupported);
            };
            if !options.is_empty() {
                return Err(StatementError::Unsupported);
            }
            DdlStatement::CreateDatabase { name, if_not_exists }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropDatabase { name: syntax.name, if_exists: syntax.if_exists }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub unlogged: bool,
    pub ignored_engines: Vec<&'sql [u8]>,
    elements: &'sql [Node],
    partition: Option<&'sql Node>,
    pub query: Option<parser::CreateTableQuery<'sql>>,
}

pub struct CreateTableElements {
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
    pub partition: Option<HashPartition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashPartition {
    pub slot: usize,
    pub count: usize,
    pub hash: bool,
}

impl HashPartition {
    fn bind<E>(node: &Node, columns: &[ColumnDefinition]) -> Result<Self, StatementError<E>> {
        let partition = node.partition().ok_or(StatementError::Unsupported)?;
        if !partition.elements.is_empty() || partition.subpartition.is_some() {
            return Err(StatementError::Unsupported);
        }
        let hash = !matches!(partition.kind, parser::PartitionKind::Range | parser::PartitionKind::List);
        let name = if hash { partition.hash_column() } else { partition.declared_column() }
            .ok_or(StatementError::Unsupported)?;
        let slot = columns.iter().position(|column| catalog_metadata::name_matches(false, &column.name, name))
            .ok_or(StatementError::UnknownColumn)?;
        if (hash && !matches!(columns[slot].data_type, ColumnKind::Signed(_)))
            || columns.iter().enumerate().any(|(i, column)| column.key_position != 0 && i != slot)
        {
            return Err(StatementError::Unsupported);
        }
        let count = if hash { partition.count.ok_or(StatementError::Unsupported)? } else { 1 };
        if !(1..=65_536).contains(&count) {
            return Err(StatementError::InvalidArgument);
        }
        Ok(Self { slot, count: count as usize, hash })
    }
}

pub struct InlineIndex {
    pub name: Vec<u8>,
    pub slot: usize,
}

impl<'sql> CreateTable<'sql> {
    pub fn query_source(&self, source: &'sql [u8], settings: crate::CompileSettings) -> Option<crate::QuerySource<'sql>> {
        self.query.as_ref().map(|query| crate::QuerySource {
            node: query.statement,
            source,
            settings,
        })
    }

    pub fn is_partitioned(&self) -> bool {
        self.partition.is_some()
    }

    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements<E>(&self) -> Result<CreateTableElements, StatementError<E>> {
        self.bind_elements_for_storage(false)
    }

    pub fn bind_elements_for_storage<E>(&self, allow_lobs: bool) -> Result<CreateTableElements, StatementError<E>> {
        let (indexes, elements): (Vec<_>, Vec<_>) = self.elements.iter()
            .partition(|element| matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        let (checks, columns): (Vec<_>, Vec<_>) = elements.into_iter()
            .partition(|element| element.check_constraint().is_some());
        let columns = binding::ddl::bind_columns_with_lobs(columns, allow_lobs).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => StatementError::Unsupported,
            binding::ddl::ColumnError::UnknownColumn => StatementError::UnknownColumn,
        })?;
        for check in checks {
            let check = check.check_constraint().ok_or(StatementError::Unsupported)?;
            let Some((subject, true)) = check.expression.null_test() else {
                return Err(StatementError::Unsupported);
            };
            let Some([name]) = subject.column_path() else { return Err(StatementError::Unsupported); };
            if !check.enforced || !columns.iter().any(|column| !column.nullable
                && catalog_metadata::name_matches(false, &column.name, name.as_text()))
            {
                return Err(StatementError::Unsupported);
            }
        }
        let indexes = bind_inline_indexes(&indexes, &columns)?;
        let partition = self.partition.map(|node| HashPartition::bind(node, &columns)).transpose()?;
        Ok(CreateTableElements { columns, indexes, partition })
    }
}

fn bind_inline_indexes<E>(elements: &[&Node], columns: &[ColumnDefinition]) -> Result<Vec<InlineIndex>, StatementError<E>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(StatementError::Unsupported);
        };
        let name = index.name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or(StatementError::Unsupported)?;
        let mut keys = index.columns();
        let key = keys.next().ok_or(StatementError::Unsupported)?;
        if index.kind != IndexKind::Normal || index.method != IndexMethod::Default
            || index.partition.is_some() || !index.options.is_empty() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction
        {
            return Err(StatementError::Unsupported);
        }
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(StatementError::DuplicateIndex);
        }
        let column = key.plain_name.ok_or(StatementError::Unsupported)?;
        let slot = columns.iter().position(|item| name_matches(false, &item.name, column))
            .ok_or(StatementError::UnknownColumn)?;
        if columns[slot].key_position != 0 || !columns[slot].data_type.supports_native_index_key() {
            return Err(StatementError::Unsupported);
        }
        indexes.push(InlineIndex { name: name.to_vec(), slot });
    }
    Ok(indexes)
}
