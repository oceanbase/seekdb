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

//! The engine accepts or rejects a named operation first. SessionSettings
//! owns the session's name stack, including shadowing. The matching frame
//! holds only resource marks, never another copy of the name.

use super::{record, SavepointCommand, Session};
use crate::rows::{DeferredCheckpoint, DeferredChecks};
use variables::Key;

pub(super) struct Scope {
    cursors: u64,
    portals: u64,
    renames: usize,
    records: Option<record::Checkpoint>,
    deferred: DeferredCheckpoint,
}

impl SavepointCommand<'_> {
    pub(super) fn outside_transaction(self) -> error::Error {
        let command = match self {
            Self::Create(_) => "SAVEPOINT",
            Self::Release(_) => "RELEASE SAVEPOINT",
            Self::Rollback(_) => "ROLLBACK TO SAVEPOINT",
        };
        sql_error::Diagnostic::error(
            sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
            format!("{command} can only be used in transaction blocks"),
        )
        .into()
    }

    pub(super) fn missing(self) -> error::Error {
        let (Self::Create(name) | Self::Release(name) | Self::Rollback(name)) = self;
        sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            format!(
                r#"savepoint "{}" does not exist"#,
                String::from_utf8_lossy(name)
            ),
        )
        .into()
    }
}

impl Session {
    pub(super) fn discard_plans(&mut self) {
        self.point_reads = Default::default();
        self.plans.clear();
        let unnamed = self.unnamed_statement.upgrade();
        for statement in self.statements.values().flatten().chain(&unnamed) {
            statement.metadata.discard_read();
        }
        *self.routine_records.get_mut() = Default::default();
        // DISCARD PLANS survives a rollback, including a second rollback to the same name.
        for scope in &mut self.savepoints {
            scope.records = None;
        }
    }

    pub(super) fn finish_command(&mut self, checks: DeferredChecks) {
        self.deferred.append(checks);
        self.discard_completed_constraints();
    }

    fn discard_completed_constraints(&self) {
        // Nested procedure calls have their own DeferredChecks but share the
        // session event queue. Only a top-level command can compact it.
        if self.savepoints.is_empty() {
            self.activity.constraints.discard_done();
        }
    }

    pub(super) fn savepoint(&mut self, command: SavepointCommand<'_>) -> error::Result<()> {
        use SavepointCommand::*;
        let tx = self
            .active
            .as_ref()
            .ok_or_else(|| command.outside_transaction())?;
        let engine = self.instance.engine();
        let result = match command {
            Create(name) => engine.savepoint_named(tx, name),
            Rollback(name) => engine.rollback_to_named(tx, name),
            Release(name) => engine.release_savepoint_named(tx, name),
        };
        if matches!(
            result,
            Err(engine::TransactionError::Outcome(
                error::transaction::Failure::InvalidSavepoint
            ))
        ) {
            return Err(command.missing());
        }
        result?;
        match command {
            Create(name) => {
                self.settings.savepoint(name);
                self.savepoints.push(Scope {
                    portals: self.portals.mark(),
                    deferred: self.deferred.checkpoint(&self.activity.constraints),
                    cursors: self.activity.cursors.get_mut().mark(),
                    renames: self.database_renames.len(),
                    records: Some(self.routine_records.get_mut().checkpoint()),
                });
            }
            Rollback(name) => {
                self.settings.rollback_to(name);
                self.restore_scope()?;
                if self.timeout(Key::TransactionTimeout).is_none() {
                    self.refresh_transaction_timeout()?;
                }
            }
            Release(name) => {
                self.settings.release(name);
                self.savepoints.truncate(self.settings.savepoint_depth());
                self.discard_completed_constraints();
            }
        }
        Ok(())
    }

    /// Both explicit ROLLBACK TO and failed statements leave the target live.
    pub(super) fn restore_scope(&mut self) -> error::Result<()> {
        self.savepoints.truncate(self.settings.savepoint_depth());
        let point = self.savepoints.last().ok_or_else(sql_error::invalid_row)?;
        self.activity.cursors.get_mut().rollback(point.cursors);
        self.database_renames.truncate(point.renames);
        if let Some(records) = &point.records {
            self.routine_records.get_mut().restore(records);
        }
        self.portals.rollback(point.portals);
        self.deferred
            .rollback_to(&point.deferred, &self.activity.constraints);
        Ok(())
    }
}
