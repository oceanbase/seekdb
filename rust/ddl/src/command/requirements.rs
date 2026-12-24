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

//! Requirements inspected before opening a transaction or staging any changes.
use crate::{table::alter::AlterTableCmd, Command};
use parser::TableReference;
use sql_error::{Diagnostic, SqlState};

/// SQL holds a rename reservation until the enclosing transaction ends.
/// A drop reservation lasts only for the execution of the statement.
pub enum DatabaseAccess<'sql> {
    Rename(&'sql str),
    Drop { name: &'sql str, force: bool },
}

impl DatabaseAccess<'_> {
    pub fn busy(&self) -> error::Error {
        if matches!(self, Self::Drop { force: true, .. }) {
            return Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "terminating active database connections is not supported",
            )
            .into();
        }
        Diagnostic::error(SqlState::OBJECT_IN_USE, "database is being accessed by other users").into()
    }
}

impl<'sql, Q> Command<'sql, Q> {
    pub fn database_access(&self) -> error::Result<Option<DatabaseAccess<'sql>>> {
        match self {
            Self::RenameDatabase(name, _) if *name == catalog::DEFAULT_DATABASE => Err(sql_error::unsupported()),
            Self::RenameDatabase(name, _) => Ok(Some(DatabaseAccess::Rename(name))),
            Self::DropDatabase { name, force, .. } => Ok(Some(DatabaseAccess::Drop { name, force: *force })),
            _ => Ok(None),
        }
    }

    pub fn schema_scope(&self) -> Option<(&'sql str, Option<&'sql str>)> {
        match self {
            Self::CreateSchema { name, owner, .. } => Some((name, *owner)),
            _ => None,
        }
    }

    pub fn concurrent_detach(&self) -> Option<(TableReference<'sql>, TableReference<'sql>)> {
        let Self::AlterTable { table, actions } = self else { return None };
        let [AlterTableCmd::Partition { child, action: parser::PartitionAction::Concurrent }] =
            actions.commands.as_slice()
        else {
            return None;
        };
        Some((*table, *child))
    }

    pub fn check_transaction_block(&self, active: bool) -> error::Result<()> {
        if !active {
            return Ok(());
        }
        let message = match self {
            Self::DropRelations(drop) => return drop.check_transaction_block(active),
            Self::CreateIndex(index) if index.concurrently => {
                "CREATE INDEX CONCURRENTLY cannot run inside a transaction block"
            }
            Self::Maintenance { vacuum: true, .. } => "VACUUM cannot run inside a transaction block",
            Self::ReindexRelation { concurrently: true, .. } => {
                "REINDEX CONCURRENTLY cannot run inside a transaction block"
            }
            Self::ReindexSchema(_) => "REINDEX SCHEMA cannot run inside a transaction block",
            Self::CreateDatabase { .. } | Self::DropDatabase { .. } => "transaction is in progress",
            _ => return Ok(()),
        };
        Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION, message).into())
    }

    pub fn check_nested(&self) -> error::Result<()> {
        use Command::*;
        match self {
            CreateIndex(index) if index.concurrently => {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                    "CREATE INDEX CONCURRENTLY cannot be executed from a function",
                )
                .into());
            }
            Maintenance { vacuum: true, .. } => {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                    "VACUUM cannot be executed from a function or procedure",
                )
                .into());
            }
            Sequence(sequence) if sequence.allowed_in_function() => {}
            Maintenance { vacuum: false, .. }
            | CreateTable(_)
            | CreatePartition { .. }
            | CreateIndex(_)
            | CreateAs { .. }
            | CreateView { .. }
            | AlterTable { .. }
            | TruncateTable { .. }
            | DropRelations(_)
            | Trigger(_)
            | Function(..)
            | Privileges(_)
            | DatabaseOwner(..)
            | RoleMembership(..)
            | CreateEnum(..)
            | CreateRange(..)
            | CreateExtension { .. }
            | DropExtension { .. }
            | Comment(..)
            | CommentDomain(..)
            | CommentFunction(..)
            | CreateDomain(..) => {}
            _ => return Err(sql_error::unsupported()),
        }
        Ok(())
    }

    /// CTAS can consume trigger rows. Materialized views use the same query
    /// path and must reject references to them. Ordinary view definitions
    /// resolve only catalog relations, even when a transition table shadows one.
    pub fn uses_transition_tables(&self) -> bool {
        matches!(self, Self::CreateAs { .. })
    }

    pub fn plan_only(&self) -> bool {
        matches!(self, Self::CreateAs { explain: Some(options), .. } if !options.analyze)
    }

    pub fn check_read_only(&self) -> error::Result<()> {
        // A DO block can contain only reads. Each nested operation is checked separately.
        let label = match self {
            Self::Block(..) => return Ok(()),
            _ if self.plan_only() => return Ok(()),
            Self::CreateAs { .. } => Some("CREATE TABLE AS"),
            Self::CreateTable(_) | Self::CreatePartition { .. } => Some("CREATE TABLE"),
            Self::DropRelations(drop) => drop.read_only_tag(),
            _ => None,
        };
        Err(label.map_or_else(|| error::transaction::Failure::ReadOnly.into(), sql_error::read_only))
    }

    pub fn creates_temporary_type(&self) -> bool {
        let in_temp = |schema: Option<&[u8]>| schema == Some(b"pg_temp");
        match self {
            Self::CreateDomain(name, ..) | Self::CreateEnum(name, ..) => in_temp(name.schema),
            Self::CreateRange(name, options) => {
                in_temp(name.schema)
                    || options.iter().any(|option| {
                        matches!(option.range_option(), Some(parser::RangeOption::Multirange(name))
                    if in_temp(name.schema.map(parser::Node::as_text)))
                    })
            }
            _ => false,
        }
    }

    pub fn needs_temporary_namespace(&self) -> bool {
        use Command::*;
        let target = match self {
            CreateTable(table) | CreateComposite(table) => Some(table.target),
            CreateRange(target, _)
            | CreateBaseType(target, _)
            | CreateEnum(target, _)
            | CreateDomain(target, ..)
            | CreateTyped(target, _) => Some(*target),
            Function(functions, _) => functions.first().filter(|f| f.body.is_some()).map(|f| TableReference {
                schema: f.name.schema.map(parser::Node::as_text),
                name: f.name.table.as_text(),
            }),
            BinaryOperator(op, _) if matches!(op.action, parser::OperatorAction::Create { .. }) => {
                Some(TableReference {
                    schema: op.name.schema.map(parser::Node::as_text),
                    name: op.name.table.as_text(),
                })
            }
            CreatePartition { target, .. }
            | CreateAs { target, .. }
            | CreateView { target, .. } => Some(*target),
            Sequence(sequence) => sequence.creation_target(),
            _ => None,
        };
        !self.plan_only() && target.is_some_and(|target| target.schema == Some(b"pg_temp"))
    }

    pub fn on_commit(&self) -> Option<(TableReference<'sql>, bool, parser::OnCommit)> {
        use Command::*;
        match self {
            CreateTable(table) => Some((table.target, table.if_not_exists, table.on_commit)),
            CreateAs { target, on_commit, if_not_exists, .. } => Some((*target, *if_not_exists, *on_commit)),
            CreatePartition { target, on_commit, .. } => Some((*target, false, *on_commit)),
            _ => None,
        }
    }
}
