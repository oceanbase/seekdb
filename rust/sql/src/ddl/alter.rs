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

use super::{unique_name, ColumnChange, CreateIndex, DdlStatement};
use crate::TableReference;
use parser::{
    AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterTableOptionSyntax, IndexKind,
    IndexMethod, Node,
};

fn column_name(node: &Node) -> error::Result<&[u8]> {
    match parser::name_parts(node) {
        [name] => Ok(name.as_text()),
        _ => Err(sql_error::unsupported()),
    }
}
pub(super) fn prepare(node: &Node) -> error::Result<DdlStatement<'_>> {
    let alter = node.alter_table().ok_or_else(sql_error::unsupported)?;
    if !alter.hints.is_empty() {
        return Err(sql_error::unsupported());
    }
    let schema = alter.name.schema.map(Node::as_text);
    let table = TableReference {
        schema,
        name: alter.name.table.as_text(),
    };
    let action = match alter.actions {
        [action] => action,
        [first, second] => {
            let Some(parser::AlterConstraintSyntax::DropNamed(drop)) = first.alter_constraint()
            else {
                return Err(sql_error::unsupported());
            };
            let Some(parser::AlterIndexSyntax::AddPrimary([key], name)) = second.alter_index()
            else {
                return Err(sql_error::unsupported());
            };
            let name = name
                .map(std::str::from_utf8)
                .transpose()
                .map_err(|_| sql_error::unsupported())?;
            return Ok(DdlStatement::AlterColumn {
                table,
                change: ColumnChange::Primary {
                    column: key.as_text(),
                    name,
                    drop: Some((drop, super::drop_behavior(first))),
                },
            });
        }
        _ => return Err(sql_error::unsupported()),
    };
    let command = if let Some(AlterTableOptionSyntax::Rename(to)) = action.alter_table_option() {
        if to.schema.is_some() {
            return Err(sql_error::unsupported());
        }
        DdlStatement::RenameTable {
            from: table,
            to: TableReference {
                schema,
                name: to.table.as_text(),
            },
        }
    } else if let Some(parser::AlterIndexSyntax::AddPrimary([key], name)) = action.alter_index() {
        let name = name
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| sql_error::unsupported())?;
        DdlStatement::AlterColumn {
            table,
            change: ColumnChange::Primary {
                column: key.as_text(),
                name,
                drop: None,
            },
        }
    } else if let Some(index) = action.index_addition() {
        let mut keys = index.columns();
        let key = keys.next().ok_or_else(sql_error::unsupported)?;
        if index.kind != IndexKind::Unique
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
        DdlStatement::AddUnique {
            generated: index.name.is_none(),
            index: CreateIndex {
                schema,
                table: table.name,
                name: unique_name(table.name, column, index.name),
                column: column.to_vec(),
                unique: true,
                if_not_exists: false,
            },
        }
    } else if let Some(parser::AlterConstraintSyntax::DropNamed(name)) = action.alter_constraint() {
        DdlStatement::DropConstraint {
            table,
            name,
            behavior: super::drop_behavior(action),
        }
    } else if let Some(AlterColumnDeclarationSyntax::Add {
        definitions: [definition],
        json_storage: None,
    }) = action.alter_column_declarations()
    {
        let column = definition
            .as_column_definition()
            .ok_or_else(sql_error::unsupported)?;
        DdlStatement::AlterColumn {
            table,
            change: ColumnChange::Add(column_name(column.name)?, definition),
        }
    } else if let Some(mutation) = action.alter_column_mutation() {
        let change = match mutation {
            AlterColumnMutationSyntax::Drop { column, .. } => {
                ColumnChange::Drop(column_name(column)?, super::drop_behavior(action))
            }
            AlterColumnMutationSyntax::Rename {
                original,
                replacement,
            } => ColumnChange::Rename(column_name(original)?, replacement.as_text()),
            AlterColumnMutationSyntax::NotNull { column, enabled } => {
                ColumnChange::NotNull(column_name(column)?, enabled)
            }
            AlterColumnMutationSyntax::Type { column, data_type } => {
                ColumnChange::Type(column_name(column)?, data_type)
            }
            AlterColumnMutationSyntax::Default { column, value } => {
                ColumnChange::Default(column_name(column)?, value)
            }
            _ => return Err(sql_error::unsupported()),
        };
        DdlStatement::AlterColumn { table, change }
    } else {
        return Err(sql_error::unsupported());
    };
    Ok(command)
}
