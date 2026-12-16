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

mod alter;
mod create;
pub(crate) use create::CreateTable;
use parser::{DatabaseDefinitionSyntax, Node, NodeKind, TableMutationSyntax, TableNameSyntax};

pub(crate) use binding::ddl::CreateIndex;

use crate::TableReference;
use ::ddl::DropBehavior;

fn drop_behavior(node: &Node) -> DropBehavior {
    if node.drop_cascade() {
        DropBehavior::Cascade
    } else {
        DropBehavior::Restrict
    }
}

pub(crate) enum DropKind {
    View,
    Table,
    Index,
}

pub(crate) enum DdlStatement<'sql> {
    TruncateTable(TableReference<'sql>),
    CreateTable(CreateTable<'sql>),
    CreateView {
        target: TableReference<'sql>,
        columns: &'sql [Node],
        query: crate::QuerySource<'sql>,
    },
    RenameTable {
        from: TableReference<'sql>,
        to: TableReference<'sql>,
    },
    AlterColumn {
        table: TableReference<'sql>,
        change: ColumnChange<'sql>,
    },
    DropRelations {
        kind: DropKind,
        behavior: DropBehavior,
        relations: Vec<TableReference<'sql>>,
        if_exists: bool,
    },
    CreateIndex(CreateIndex<'sql>),
    AddUnique {
        index: CreateIndex<'sql>,
        generated: bool,
    },
    DropConstraint {
        behavior: DropBehavior,
        table: TableReference<'sql>,
        name: &'sql [u8],
    },
    DropIndex {
        table: TableReference<'sql>,
        name: &'sql [u8],
    },
    CreateSchema {
        name: &'sql str,
        if_absent: bool,
    },
    RenameSchema {
        name: &'sql str,
        dest: &'sql str,
    },
    DropSchema {
        names: Vec<&'sql str>,
        behavior: DropBehavior,
        if_exists: bool,
    },
    CreateDatabase {
        name: &'sql str,
        if_not_exists: bool,
    },
    DropDatabase {
        name: &'sql str,
        if_exists: bool,
    },
}

pub(crate) enum ColumnChange<'sql> {
    Add(&'sql [u8], &'sql Node),
    Drop(&'sql [u8], DropBehavior),
    Rename(&'sql [u8], &'sql [u8]),
    Type(&'sql [u8], &'sql Node),
    NotNull(&'sql [u8], bool),
    Primary {
        column: &'sql [u8],
        name: Option<&'sql str>,
        drop: Option<(&'sql [u8], DropBehavior)>,
    },
    Default(&'sql [u8], Option<&'sql Node>),
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl<'a>(
    node: &'a Node,
    source: &'a [u8],
    settings: crate::CompileSettings,
) -> error::Result<Option<DdlStatement<'a>>> {
    let ddl = match node.kind() {
        NodeKind::CreateView => {
            let view = node.view_definition().ok_or_else(sql_error::unsupported)?;
            if view.alter
                || view.replace
                || !view.definer.is_empty()
                || !matches!(view.check, parser::ViewCheck::None)
            {
                return Err(sql_error::unsupported());
            }
            let name = TableNameSyntax::from_relation(view.relation);
            DdlStatement::CreateView {
                target: TableReference {
                    schema: name.schema.map(Node::as_text),
                    name: name.table.as_text(),
                },
                columns: view.columns,
                query: crate::QuerySource {
                    node: view.query,
                    source,
                    settings,
                },
            }
        }
        NodeKind::CreateTable => DdlStatement::CreateTable(create::prepare(node)?),
        NodeKind::AlterTable => alter::prepare(node)?,
        NodeKind::TruncateTable => {
            let Some(TableMutationSyntax::Truncate(name)) = node.table_mutation() else {
                return Err(sql_error::unsupported());
            };
            DdlStatement::TruncateTable(TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            })
        }
        NodeKind::DropView | NodeKind::DropTable | NodeKind::DropNamedIndex => {
            let (kind, relations, if_exists) = if node.kind() == NodeKind::DropNamedIndex {
                let (names, optional) = node.drop_targets().ok_or_else(sql_error::unsupported)?;
                (DropKind::Index, names, optional)
            } else {
                let Some(TableMutationSyntax::Drop {
                    relations,
                    view,
                    temporary: false,
                    if_exists,
                }) = node.table_mutation()
                else {
                    return Err(sql_error::unsupported());
                };
                (
                    if view {
                        DropKind::View
                    } else {
                        DropKind::Table
                    },
                    relations,
                    if_exists,
                )
            };
            let relations = relations
                .iter()
                .map(|relation| {
                    let name = TableNameSyntax::from_relation(relation);
                    TableReference {
                        schema: name.schema.map(Node::as_text),
                        name: name.table.as_text(),
                    }
                })
                .collect();
            DdlStatement::DropRelations {
                kind,
                behavior: drop_behavior(node),
                relations,
                if_exists,
            }
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or_else(sql_error::unsupported)?,
        ),
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    schema: syntax.table.schema.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateSchema | NodeKind::RenameSchema => {
            let (name, dest, optional) = node.schema_change().ok_or_else(sql_error::unsupported)?;
            let name = std::str::from_utf8(name).map_err(|_| sql_error::syntax())?;
            match node.kind() {
                NodeKind::CreateSchema => DdlStatement::CreateSchema {
                    name,
                    if_absent: optional,
                },
                _ => DdlStatement::RenameSchema {
                    name,
                    dest: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)
                        .map_err(|_| sql_error::syntax())?,
                },
            }
        }
        NodeKind::DropSchema => {
            let (targets, if_exists) = node.drop_targets().ok_or_else(sql_error::unsupported)?;
            let names = targets
                .iter()
                .map(|n| std::str::from_utf8(n.as_text()).map_err(|_| sql_error::syntax()))
                .collect::<Result<_, _>>()?;
            DdlStatement::DropSchema {
                names,
                if_exists,
                behavior: drop_behavior(node),
            }
        }
        NodeKind::CreateDatabase => {
            let Some(definition @ DatabaseDefinitionSyntax::Create {
                name,
                if_not_exists,
                ..
            }) = node.database_definition()
            else {
                return Err(sql_error::unsupported());
            };
            // All databases in this catalog use UTF-8 with C collation.
            // Validate explicit declarations before the catalog edit.
            let collation = binding::ddl::default_text_collation(definition.options())
                .map_err(|_| sql_error::unsupported())?;
            if collation.is_some_and(|rule| rule != charset::TextCollation::DEFAULT) {
                return Err(sql_error::unsupported());
            }
            DdlStatement::CreateDatabase {
                name: std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
                if_not_exists,
            }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropDatabase {
                name: std::str::from_utf8(syntax.name).map_err(|_| sql_error::syntax())?,
                if_exists: syntax.if_exists,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

#[derive(Debug, thiserror::Error)]
#[error("type \"{name}\" does not exist")]
pub(crate) struct MissingType {
    name: String,
    pub offset: usize,
}

pub(crate) fn resolve_column_type(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
) -> error::Result<()> {
    let Some((schema, name)) = parser::expression::declared_type_name(target) else {
        return Ok(());
    };
    let oid = resolver
        .type_oid(schema, name)?
        .ok_or_else(|| MissingType {
            name: name.to_owned(),
            offset: target.span().start,
        })?;
    if !oid.is_builtin() {
        return Err(sql_error::unsupported());
    }
    Ok(())
}

pub(crate) fn column_error(error: binding::ddl::ColumnError) -> error::Error {
    use binding::ddl::ColumnError;
    use catalog_types::integer_defaults::DecodeError;
    match error {
        ColumnError::Unsupported => sql_error::unsupported(),
        ColumnError::UnknownColumn => crate::diagnostic::unknown_column(),
        ColumnError::DuplicateColumn => crate::diagnostic::duplicate_column(),
        ColumnError::MultiplePrimaryKeys => crate::diagnostic::invalid_definition(),
        ColumnError::ConflictingAttributes => sql_error::syntax(),
        ColumnError::InvalidBoolean => scalar::Error::InvalidText.into(),
        ColumnError::TypeMismatch => sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            "default expression has incompatible type",
        )
        .into(),
        ColumnError::IntegerDefault(DecodeError::Invalid) => {
            scalar::Error::InvalidIntegerText.into()
        }
        ColumnError::IntegerDefault(DecodeError::OutOfRange) => {
            scalar::Error::IntegerDomainOutOfRange.into()
        }
    }
}

fn unique_name(table: &[u8], column: &[u8], explicit: Option<&[u8]>) -> Vec<u8> {
    explicit.map_or_else(|| [table, b"_", column, b"_key"].concat(), <[u8]>::to_vec)
}
