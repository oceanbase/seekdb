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
use super::{Command, Operation};
use crate::table::alter::AlterTableCmd;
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

impl<'sql> Command<'sql> {
    /// Describing or validating a query-backed creation does not execute it.
    pub fn creation(&self) -> Option<&super::CreateAs<'sql>> {
        match &self.0 {
            Operation::CreateAs(creation) => Some(creation),
            _ => None,
        }
    }

    /// PL executes a nested DO with the caller's block depth and notices.
    pub fn inline_block(&self) -> Option<(Option<&'sql [u8]>, &'sql [u8], parser::Span)> {
        match self.0 {
            Operation::Block(language, source, span) => Some((language, source, span)),
            _ => None,
        }
    }

    pub fn restricted_write_label(&self) -> &'static str {
        match self.0 {
            Operation::AlterTable { .. } => "ALTER TABLE",
            Operation::CommentFunction(..) | Operation::CommentDomain(..) => "COMMENT",
            _ => "a utility command",
        }
    }

    pub fn database_access(&self) -> error::Result<Option<DatabaseAccess<'sql>>> {
        match &self.0 {
            Operation::RenameDatabase(name, _) if *name == catalog::DEFAULT_DATABASE => Err(sql_error::unsupported()),
            Operation::RenameDatabase(name, _) => Ok(Some(DatabaseAccess::Rename(name))),
            Operation::DropDatabase { name, force, .. } => Ok(Some(DatabaseAccess::Drop { name, force: *force })),
            _ => Ok(None),
        }
    }

    pub fn schema_scope(&self) -> Option<(&'sql str, Option<&'sql str>)> {
        match &self.0 {
            Operation::CreateSchema { name, owner, .. } => Some((name, *owner)),
            _ => None,
        }
    }

    pub fn concurrent_detach(&self) -> Option<(TableReference<'sql>, TableReference<'sql>)> {
        let Operation::AlterTable { table, actions } = &self.0 else { return None };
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
        let message = match &self.0 {
            Operation::DropRelations(drop) => return drop.check_transaction_block(active),
            Operation::CreateIndex(index) if index.concurrently => {
                "CREATE INDEX CONCURRENTLY cannot run inside a transaction block"
            }
            Operation::Maintenance { vacuum: true, .. } => "VACUUM cannot run inside a transaction block",
            Operation::ReindexRelation { concurrently: true, .. } => {
                "REINDEX CONCURRENTLY cannot run inside a transaction block"
            }
            Operation::ReindexSchema(_) => "REINDEX SCHEMA cannot run inside a transaction block",
            Operation::CreateDatabase { .. } | Operation::DropDatabase { .. } => "transaction is in progress",
            _ => return Ok(()),
        };
        Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION, message).into())
    }

    pub fn check_nested(&self) -> error::Result<()> {
        use Operation::*;
        match &self.0 {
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
            | CreateAs(_)
            | CreateView { .. }
            | AlterTable { .. }
            | TruncateTable { .. }
            | DropRelations(_)
            | Trigger(_)
            | Function(..)
            | Privileges(_)
            | DatabaseOwner(..)
            | CreateExtension { .. }
            | DropExtension { .. }
            | Comment(..)
            | CommentDomain(..)
            | CommentFunction(..) => {}
            _ if self.allowed_in_sql_body() => {}
            _ => return Err(sql_error::unsupported()),
        }
        Ok(())
    }

    /// CTAS can consume trigger rows. Materialized views use the same query
    /// path and must reject references to them. Ordinary view definitions
    /// resolve only catalog relations, even when a transition table shadows one.
    pub fn uses_transition_tables(&self) -> bool {
        self.creation().is_some()
    }

    pub(super) fn plan_only(&self) -> bool {
        self.creation().is_some_and(super::CreateAs::plan_only)
    }

    pub fn check_read_only(&self) -> error::Result<()> {
        // A DO block can contain only reads. Each nested operation is checked separately.
        let label = match &self.0 {
            Operation::Block(..) => return Ok(()),
            _ if self.plan_only() => return Ok(()),
            Operation::CreateAs(_) => Some("CREATE TABLE AS"),
            Operation::CreateTable(_) | Operation::CreatePartition { .. } => Some("CREATE TABLE"),
            Operation::DropRelations(drop) => drop.read_only_tag(),
            _ => None,
        };
        Err(label.map_or_else(|| error::transaction::Failure::ReadOnly.into(), sql_error::read_only))
    }

    /// SQL routines allow a smaller set of utility commands than PL blocks.
    /// Use the same decision when checking the body and when it runs.
    pub fn allowed_in_sql_body(&self) -> bool {
        match &self.0 {
            Operation::RoleMembership(_) => true,
            Operation::Type(command) => command.allowed_in_function(),
            _ => false,
        }
    }

    pub fn creates_temporary_type(&self) -> bool {
        matches!(&self.0, Operation::Type(command) if command.creates_temporary_type())
    }

    pub fn needs_temporary_namespace(&self) -> bool {
        use Operation::*;
        let target = match &self.0 {
            CreateTable(table) => Some(table.target),
            Type(command) => command.creation_target(),
            CreateTyped(target, _) => Some(*target),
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
            | CreateView { target, .. } => Some(*target),
            Sequence(sequence) => sequence.creation_target(),
            CreateAs(command) => Some(command.target),
            _ => None,
        };
        !self.plan_only() && target.is_some_and(|target| target.schema == Some(b"pg_temp"))
    }

    pub(super) fn on_commit(&self) -> Option<(TableReference<'sql>, bool, parser::OnCommit)> {
        use Operation::*;
        match &self.0 {
            CreateTable(table) => Some((table.target, table.if_not_exists, table.on_commit)),
            CreateAs(command) => Some((command.target, command.if_not_exists, command.on_commit())),
            CreatePartition { target, on_commit, .. } => Some((*target, false, *on_commit)),
            _ => None,
        }
    }
}
