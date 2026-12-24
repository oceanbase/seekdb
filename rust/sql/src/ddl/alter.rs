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

use super::{ColumnChange, DdlStatement};
use crate::TableReference;
use parser::{
    AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterTableOptionSyntax, IndexKind,
    Node,
};

fn column_name(node: &Node) -> error::Result<&[u8]> {
    match parser::name_parts(node) {
        [name] => Ok(name.as_text()),
        _ => Err(sql_error::unsupported()),
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlterOrigin {
    Table,
    View,
    Composite,
}

/// Each SQL subcommand has one owner. Stable sorting keeps source order
/// within a pass, including repeated options and constraint names.
pub(crate) struct AlterTable<'a> {
    pub origin: AlterOrigin,
    pub only: bool,
    pub if_exists: bool,
    pub commands: Vec<AlterTableCmd<'a>>,
}

pub(crate) enum AlterTableCmd<'a> {
    Rename { to: &'a [u8], index: bool },
    RenameConstraint { from: &'a [u8], to: &'a [u8], only: bool },
    Attribute(catalog::AttributeChange<'a>),
    Owner(&'a [u8]),
    Exclude(super::CreateIndex<'a>),
    ReplicaIdentity(catalog::ReplicaIdentity<'a>),
    Cluster(Option<&'a str>),
    TriggerMode(catalog::TriggerChange<'a>),
    SetPersistence(bool),
    WithoutOids,
    SetSchema(&'a str),
    OfType(Option<TableReference<'a>>),
    Inheritance { parent: TableReference<'a>, detach: bool },
    Partition {
        child: TableReference<'a>,
        action: parser::PartitionAction<'a>,
    },
    Options(bool, &'a [Node]),
    DropConstraint {
        name: &'a [u8],
        behavior: super::DropBehavior,
        if_exists: bool,
    },
    Column(ColumnChange<'a>),
    AddIndex(catalog::InlineIndex),
    UsingIndex { index: &'a str, name: Option<&'a str>, primary: bool, offset: usize },
    AddCheck(parser::CheckConstraintSyntax<'a>),
    AddForeignKey(super::definition::ForeignKey<'a>),
    AddNotNull(&'a [u8], &'a Node),
    NotNullInheritance(&'a [u8], bool),
    LocalNotNull(&'a [u8], bool),
    Validate(&'a [u8]),
    Properties(&'a [u8], Option<parser::ConstraintTiming>, Option<bool>),
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
enum Pass {
    Drop,
    AlterType,
    AddColumn,
    Attributes,
    Primary,
    Index,
    Default,
    Constraint,
    Validate,
    Misc,
}

impl Pass {
    const COUNT: usize = Self::Misc as usize + 1;
}

impl AlterTableCmd<'_> {
    fn pass(&self) -> Pass {
        match self {
            Self::DropConstraint { .. } => Pass::Drop,
            Self::Column(change) => change.pass(),
            Self::Exclude(_) | Self::AddIndex(_) | Self::UsingIndex { .. } => Pass::Index,
            Self::LocalNotNull(..) | Self::NotNullInheritance(..) | Self::AddNotNull(..) | Self::AddCheck(_) | Self::AddForeignKey(_) => Pass::Constraint,
            Self::Validate(_) | Self::Properties(..) => Pass::Validate,
            Self::Attribute(_) => Pass::Attributes,
            Self::Rename { .. } | Self::RenameConstraint { .. }
            | Self::TriggerMode(_) | Self::ReplicaIdentity(_) | Self::Cluster(_) | Self::Owner(_) | Self::SetPersistence(_) | Self::WithoutOids | Self::OfType(_) | Self::SetSchema(_)
            | Self::Partition { .. } | Self::Inheritance { .. }
            | Self::Options(..) => Pass::Misc,
        }
    }
}

impl<'a> AlterTable<'a> {
    pub(super) fn single(
        table: TableReference<'a>,
        command: AlterTableCmd<'a>,
    ) -> DdlStatement<'a> {
        DdlStatement::AlterTable {
            table,
            actions: Self {
                origin: AlterOrigin::Table,
                only: false,
                if_exists: false,
                commands: vec![command],
            },
        }
    }

    pub(crate) fn mode(&self) -> ::ddl::AlterMode {
        use ::ddl::AlterMode;
        self.commands
            .iter()
            .map(|command| match command {
                AlterTableCmd::TriggerMode(_) | AlterTableCmd::Attribute(_) | AlterTableCmd::Validate(_) | AlterTableCmd::Options(..) | AlterTableCmd::Cluster(_) => AlterMode::Validate,
                AlterTableCmd::AddForeignKey(_) => AlterMode::ForeignKey,
                AlterTableCmd::Properties(..)
                | AlterTableCmd::Column(_)
                | AlterTableCmd::LocalNotNull(..) | AlterTableCmd::NotNullInheritance(..)
                | AlterTableCmd::AddNotNull(..)
                | AlterTableCmd::AddCheck(_)
                | AlterTableCmd::Exclude(_) | AlterTableCmd::AddIndex(_) | AlterTableCmd::UsingIndex { .. }
                | AlterTableCmd::DropConstraint { .. }
                | AlterTableCmd::Rename { .. } | AlterTableCmd::RenameConstraint { .. }
                | AlterTableCmd::Partition { .. } | AlterTableCmd::Inheritance { .. }
                | AlterTableCmd::ReplicaIdentity(_) | AlterTableCmd::Owner(_) | AlterTableCmd::SetPersistence(_) | AlterTableCmd::WithoutOids | AlterTableCmd::OfType(_) | AlterTableCmd::SetSchema(_) => AlterMode::Definition,
            })
            .max()
            .unwrap_or(AlterMode::Definition)
    }
}

pub(super) fn prepare(node: &Node) -> error::Result<DdlStatement<'_>> {
    let alter = node.alter_table().ok_or_else(sql_error::unsupported)?;
    if !alter.hints.is_empty() || alter.actions.is_empty() {
        return Err(sql_error::unsupported());
    }
    let table = TableReference {
        schema: alter.name.schema.map(Node::as_text),
        name: alter.name.table.as_text(),
    };
    let mut commands = Vec::with_capacity(alter.actions.len());
    for action in alter.actions {
        let command = bind_command(table.name, action, alter.only)?;
        if alter.only && !matches!(command,
            AlterTableCmd::TriggerMode(_) | AlterTableCmd::LocalNotNull(..) | AlterTableCmd::Properties(..) | AlterTableCmd::AddCheck(_) | AlterTableCmd::AddForeignKey(_) | AlterTableCmd::Attribute(_)
            | AlterTableCmd::Exclude(_) | AlterTableCmd::AddIndex(_) | AlterTableCmd::Column(ColumnChange::Primary { .. } | ColumnChange::Storage { .. } | ColumnChange::Compression { .. } | ColumnChange::Rename(..)
                | ColumnChange::Drop { .. } | ColumnChange::Add { .. } | ColumnChange::Generation { .. } | ColumnChange::Identity { .. })
            | AlterTableCmd::WithoutOids | AlterTableCmd::DropConstraint { .. } | AlterTableCmd::RenameConstraint { .. }
            | AlterTableCmd::Rename { .. } | AlterTableCmd::ReplicaIdentity(_)
        ) {
            return Err(sql_error::unsupported());
        }
        if alter.actions.len() != 1
            && matches!(
                command,
                AlterTableCmd::SetSchema(_) | AlterTableCmd::OfType(_) | AlterTableCmd::Inheritance { .. } | AlterTableCmd::ReplicaIdentity(_) | AlterTableCmd::Owner(_) | AlterTableCmd::Rename { .. } | AlterTableCmd::RenameConstraint { .. } | AlterTableCmd::Column(ColumnChange::Rename(..))
            )
        {
            return Err(sql_error::unsupported());
        }
        commands.push(command);
    }
    query::permutation::group_by::<{ Pass::COUNT }, _>(&mut commands, |cmd| cmd.pass() as usize);
    Ok(DdlStatement::AlterTable {
        table,
        actions: AlterTable {
            origin: AlterOrigin::Table,
            only: alter.only,
            if_exists: alter.if_exists,
            commands,
        },
    })
}

fn bind_command<'a>(table: &'a [u8], action: &'a Node, only: bool) -> error::Result<AlterTableCmd<'a>> {
    use AlterTableCmd::*;
    if let Some((mode, name, user_only)) = action.trigger_mode() {
        return Ok(TriggerMode(catalog::TriggerChange {
            mode, name: name.map(std::str::from_utf8).transpose()?, user_only, only,
        }));
    }
    if let Some(unlogged) = action.table_persistence() {
        return Ok(SetPersistence(unlogged));
    }
    if action.kind() == parser::NodeKind::SetSchema {
        return Ok(SetSchema(std::str::from_utf8(action.as_text())?));
    }
    if let Some(ty) = action.table_of() {
        return Ok(OfType(ty.map(|name| TableReference {
            schema: name.schema.map(Node::as_text),
            name: name.table.as_text(),
        })));
    }
    if let Some((index, name, primary)) = action.constraint_using_index() {
        return Ok(UsingIndex {
            offset: action.span().start,
            index: std::str::from_utf8(index)?,
            name: name.map(std::str::from_utf8).transpose()?,
            primary,
        });
    }
    if let Some(mut index) = super::definition::exclusion(table, action)? {
        index.only = only;
        return Ok(Exclude(index));
    }
    if let Some((kind, index)) = action.replica_identity() {
        use catalog::ReplicaIdentity as Identity;
        return Ok(ReplicaIdentity(match (kind, index) {
            (b"d", _) => Identity::Default,
            (b"f", _) => Identity::Full,
            (b"n", _) => Identity::Nothing,
            (b"i", Some(index)) => Identity::Index(std::str::from_utf8(index)?),
            _ => return Err(sql_error::syntax()),
        }));
    }
    if action.kind() == parser::NodeKind::PgCluster {
        let index = std::str::from_utf8(action.as_text())?;
        return Ok(Cluster((!index.is_empty()).then_some(index)));
    }
    if action.kind() == parser::NodeKind::PgWithoutOids {
        return Ok(WithoutOids);
    }
    if let Some((name, method)) = action.alter_column_compression() {
        return Ok(Column(ColumnChange::Compression { name, method, only }));
    }
    if let Some((name, strategy)) = action.alter_column_storage() {
        return Ok(Column(ColumnChange::Storage { name, strategy, only }));
    }
    if let Some(column) = action.not_null_column() {
        return Ok(AddNotNull(column, action));
    }
    if let Some((parent, detach)) = action.alter_inheritance() {
        return Ok(Inheritance {
            parent: TableReference {
                schema: parent.schema.map(Node::as_text),
                name: parent.table.as_text(),
            },
            detach,
        });
    }
    if let Some((field, reset, options)) = action.attribute_options() {
        let changes = super::options::bind_attribute(options, reset)?;
        return Ok(Attribute(catalog::AttributeChange {
            column: catalog::AttributeColumn::Name(std::str::from_utf8(field)?),
            setting: catalog::AttributeSetting::Options(changes),
            index: false,
        }));
    }
    if let Some((field, number, target, index)) = action.alter_statistics() {
        use sql_error::{Diagnostic, SqlState};
        let column = match number {
            Some(n @ 1..=32767) => catalog::AttributeColumn::Number(n as i16),
            Some(_) => return Err(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE, "column number must be in range from 1 to 32767",
            ).at_offset(field.span().start).into()),
            None => catalog::AttributeColumn::Name(std::str::from_utf8(field.as_text())?),
        };
        if target < -1 {
            return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                format!("statistics target {target} is too low")).into());
        }
        return Ok(Attribute(catalog::AttributeChange { column, setting: catalog::AttributeSetting::Statistics(target), index }));
    }
    if action.kind() == parser::NodeKind::PgOwner { return Ok(Owner(action.as_text())); }
    if let Some((reset, nodes)) = action.alter_storage_options() {
        return Ok(Options(reset, nodes));
    }
    if let Some(AlterTableOptionSyntax::Rename { to, index }) = action.alter_table_option() {
        if to.schema.is_some() {
            return Err(sql_error::unsupported());
        }
        return Ok(Rename { to: to.table.as_text(), index });
    }
    if let Some(parser::AlterIndexSyntax::AddPrimary(keys, name, include)) = action.alter_index() {
        if keys.len() > 1 || !include.is_empty() || !matches!(action.key_timing(), parser::ConstraintTiming::Immediate) {
            let include = include.iter().map(|k| k.as_text().to_vec()).collect();
            let columns = keys.iter().map(|k| k.as_text().to_vec()).collect();
            let mut key = super::definition::primary(table, columns, include, name);
            key.timing = super::definition::key_timing(action.key_timing());
            return Ok(AddIndex(key));
        }
    }
    if let Some(index) = action.index_addition() {
        if index.kind != IndexKind::Unique {
            return Err(sql_error::unsupported());
        }
        return Ok(AddIndex(super::definition::table_index(table, index)?));
    }
    Ok(match action.alter_constraint() {
        Some(parser::AlterConstraintSyntax::Rename(from, to)) => RenameConstraint { from, to, only },
        Some(parser::AlterConstraintSyntax::DropNamed { name, if_exists }) => DropConstraint {
            name,
            if_exists,
            behavior: super::drop_behavior(action),
        },
        Some(parser::AlterConstraintSyntax::AddForeignKey(key)) => {
            AddForeignKey(super::definition::ForeignKey { inline: None, key })
        }
        Some(parser::AlterConstraintSyntax::AddCheck(check)) => AddCheck(check),
        Some(parser::AlterConstraintSyntax::Inheritance(name, local)) => NotNullInheritance(name, local),
        Some(parser::AlterConstraintSyntax::Properties { name, timing, enforced, conflict }) => {
            if let Some((offset, message)) = conflict {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                    message).at_offset(offset).into());
            }
            Properties(name, timing, enforced)
        }
        Some(parser::AlterConstraintSyntax::NotValid(offset)) => return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED, "constraints cannot be altered to be NOT VALID"
        ).at_offset(offset).into()),
        Some(parser::AlterConstraintSyntax::Validate(name)) => Validate(name),
        _ => match column_change(action)? {
            ColumnChange::NotNull(name, enabled) if only => LocalNotNull(name, enabled),
            change => Column(change),
        },
    })
}

impl ColumnChange<'_> {
    fn pass(&self) -> Pass {
        match self {
            Self::Drop { .. } | Self::NotNull(_, false) | Self::Default(_, None) => Pass::Drop,
            Self::Identity {
                change: parser::IdentityChange::Drop { .. },
                ..
            } => Pass::Drop,
            Self::Identity { .. } | Self::Storage { .. } | Self::Compression { .. } => Pass::Attributes,
            Self::Generation {
                expression: None, ..
            } => Pass::Drop,
            Self::Generation {
                expression: Some(_),
                ..
            } => Pass::Attributes,
            Self::Type { .. } => Pass::AlterType,
            Self::Add { .. } => Pass::AddColumn,
            Self::Rename(..) | Self::NotNull(_, true) => Pass::Attributes,
            Self::Primary { .. } => Pass::Primary,
            Self::Default(_, Some(_)) => Pass::Default,
        }
    }
}

pub(crate) struct AttributeAction<'a> {
    pub change: ColumnChange<'a>,
    pub behavior: super::DropBehavior,
}

pub(super) fn attributes(actions: &[Node]) -> error::Result<Vec<AttributeAction<'_>>> {
    let mut result = Vec::with_capacity(actions.len());
    for action in actions {
        let change = column_change(action.composite_action().ok_or_else(sql_error::syntax)?)?;
        if actions.len() > 1 && matches!(change, ColumnChange::Rename(..)) {
            return Err(sql_error::syntax());
        }
        result.push(AttributeAction { change, behavior: super::drop_behavior(action) });
    }
    query::permutation::group_by::<{ Pass::COUNT }, _>(&mut result, |action| action.change.pass() as usize);
    Ok(result)
}

fn column_change(action: &Node) -> error::Result<ColumnChange<'_>> {
    if let Some(parser::AlterIndexSyntax::AddPrimary([key], name, [])) = action.alter_index() {
        let name = name
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| sql_error::unsupported())?;
        return Ok(ColumnChange::Primary {
            column: key.as_text(),
            name,
        });
    }
    if let Some(AlterColumnDeclarationSyntax::Add {
        definitions: [definition],
        json_storage: None,
        if_not_exists,
    }) = action.alter_column_declarations()
    {
        let column = definition
            .as_column_definition()
            .ok_or_else(sql_error::unsupported)?;
        return Ok(ColumnChange::Add {
            name: column_name(column.name)?,
            definition,
            if_not_exists,
        });
    } else if let Some(mutation) = action.alter_column_mutation() {
        let change = match mutation {
            AlterColumnMutationSyntax::Drop {
                column, if_exists, ..
            } => ColumnChange::Drop {
                name: column_name(column)?,
                behavior: super::drop_behavior(action),
                if_exists,
            },
            AlterColumnMutationSyntax::Rename {
                original,
                replacement,
            } => ColumnChange::Rename(column_name(original)?, replacement.as_text()),
            AlterColumnMutationSyntax::NotNull { column, enabled } => {
                ColumnChange::NotNull(column_name(column)?, enabled)
            }
            AlterColumnMutationSyntax::Type {
                column,
                data_type,
                collation,
                using,
            } => ColumnChange::Type {
                name: column_name(column)?,
                data_type,
                collation,
                column,
                using,
            },
            AlterColumnMutationSyntax::Identity { column, change } => ColumnChange::Identity {
                name: column_name(column)?,
                change,
            },
            AlterColumnMutationSyntax::Generation {
                column,
                expression,
                if_exists,
            } => ColumnChange::Generation {
                name: column_name(column)?,
                expression,
                if_exists,
            },
            AlterColumnMutationSyntax::Default { column, value } => {
                ColumnChange::Default(column_name(column)?, value)
            }
            _ => return Err(sql_error::unsupported()),
        };
        return Ok(change);
    }
    Err(sql_error::unsupported())
}
