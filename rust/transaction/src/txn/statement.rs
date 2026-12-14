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

use error::transaction::Failure as TxFailure;
use std::sync::{atomic::Ordering, Arc};

use super::{
    insert_range, log, validate_savepoint_name, Engine, Error, Event, Outcome, OwnWrites, Result,
    Savepoint, SavepointEntry, SavepointScope, Snapshot, State, Statement, Transaction,
};

impl Engine {
    pub fn begin_statement(&self, tx: &Transaction) -> Result<Statement> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        self.pin_repeatable_read(&state, tx)?;
        let mut snapshot = self.snapshot_locked(&state, Some(tx))?;
        let boundary = self.create_savepoint(&state, tx, None)?;
        snapshot.statement = Some(boundary.index);
        Ok(Statement { snapshot, boundary })
    }

    pub fn statement_snapshot(&self, statement: &Statement) -> Result<Snapshot> {
        let snapshot = &statement.snapshot;
        self.reader.check_owner(&snapshot.handles.reader.owner)?;
        snapshot.validate_view()?;
        if self.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        Ok(snapshot.clone())
    }

    /// Refresh the transaction's own writes without advancing the statement's committed snapshot.
    pub fn statement_current_snapshot(
        &self,
        tx: &Transaction,
        statement: &Statement,
    ) -> Result<Snapshot> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        self.current_statement_snapshot(tx, statement)
    }

    /// Renew a serial statement's snapshot while preserving its rollback boundary.
    pub fn renew_statement_snapshot(
        &self,
        tx: &Transaction,
        statement: &mut Statement,
    ) -> Result<Snapshot> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let mut snapshot = self.snapshot_locked(&state, Some(tx))?;
        snapshot.statement = Some(statement.boundary.index);
        statement.snapshot = snapshot.clone();
        Ok(snapshot)
    }

    pub(super) fn current_statement_snapshot(
        &self,
        tx: &Transaction,
        statement: &Statement,
    ) -> Result<Snapshot> {
        let state = self.reader.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let entry = &state.transactions[&tx.id];
        let mut snapshot = statement.snapshot.clone();
        snapshot.view.transaction = Some(OwnWrites {
            tx: tx.id,
            sequence: entry.current_sequence(),
            view_clock: entry.view_clock(),
        });
        Ok(snapshot)
    }

    pub fn end_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let operation = if rollback {
            tx.lock_for_rollback()?
        } else {
            tx.lock_operation()?
        };
        operation.require_serial()?;
        self.end_statement_locked(tx, statement, rollback)
    }

    pub(super) fn end_statement_locked(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<()> {
        self.reader.check_owner(&statement.boundary.owner)?;
        let boundary = &statement.boundary;
        if boundary.tx != tx.id {
            return Err(Error::InvalidStatement);
        }
        if rollback {
            self.rollback_to_locked(tx, boundary.index, true)
        } else {
            let transaction = statement
                .snapshot
                .handles
                .transaction
                .as_ref()
                .ok_or(Error::InvalidStatement)?;
            let mut read = transaction.read.lock().unwrap();
            if self.reader.fenced.load(Ordering::Acquire) {
                return Err(Error::Fenced);
            }
            if transaction.visibility.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            if read
                .savepoints
                .as_deref_mut()
                .and_then(|points| points.boundaries.remove(&boundary.index))
                .is_none()
            {
                return Err(Error::InvalidStatement);
            }
            Ok(())
        }
    }

    /// Let a single-statement transaction retry with a fresh snapshot after undo.
    /// The transaction ID and any registered wait edge survive the retry.
    pub fn refresh_retry_snapshot(&self, tx: &Transaction) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let live_rows = entry.current_sequence() != 0
            && entry
                .visibility
                .with_undo_ranges(|undo| undo.get(&0) != Some(&entry.current_sequence()));
        let mut read = entry.read_state();
        if live_rows
            || entry.workspace().effects.is_some()
            || read
                .savepoints
                .as_ref()
                .is_some_and(|points| !points.boundaries.is_empty())
            || state.live.locks_by_transaction.contains_key(&tx.id)
            || state.live.schema_locks.contains_key(&tx.id)
            || state.live.transient_object_locks.contains_key(&tx.id)
            || state
                .live
                .tablet_write_reservations
                .values()
                .any(|reservation| reservation.owner == tx.id)
        {
            return Err(Error::InvalidStatement);
        }
        read.reservation = None;
        Ok(())
    }

    pub fn savepoint(&self, tx: &Transaction) -> Result<Savepoint> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        self.create_savepoint(&state, tx, None)
    }

    /// Discard an anonymous savepoint while retaining the writes made after it.
    pub fn release_savepoint(&self, tx: &Transaction, point: &Savepoint) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        self.reader.check_owner(&point.owner)?;
        if point.tx != tx.id {
            return Err(TxFailure::InvalidSavepoint.into());
        }
        let operation = tx.lock_operation()?;
        operation.require_serial()?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        entry
            .read_state()
            .savepoints
            .as_deref_mut()
            .and_then(|points| points.boundaries.remove(&point.index))
            .ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
        Ok(())
    }

    /// Open a lexical scope for named savepoints within the same transaction.
    pub fn begin_savepoint_scope(&self, tx: &Transaction) -> Result<SavepointScope> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read.savepoints.get_or_insert_with(Default::default);
        let index = points.view_clock.checked_add(1).ok_or(Error::Exhausted)?;
        points.view_clock = index;
        points.scopes.push(index);
        Ok(SavepointScope {
            owner: Arc::clone(&self.reader.owner),
            tx: tx.id,
            index,
        })
    }

    /// Release inner names, keeping their writes and restoring the caller's names.
    pub fn end_savepoint_scope(&self, tx: &Transaction, scope: &SavepointScope) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        self.reader.check_owner(&scope.owner)?;
        if scope.tx != tx.id {
            return Err(TxFailure::InvalidSavepoint.into());
        }
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read
            .savepoints
            .as_deref_mut()
            .ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
        if points.scopes.last().copied() != Some(scope.index) {
            return Err(TxFailure::InvalidSavepoint.into());
        }
        points.scopes.pop();
        points
            .boundaries
            .retain(|id, point| *id < scope.index || point.name.is_none());
        Ok(())
    }

    pub fn savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.set_named_savepoint(tx, name, true)
    }

    pub fn ensure_named_savepoint(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.set_named_savepoint(tx, name, false)
    }

    /// Report surviving row writes or storage effects since a named savepoint,
    /// or since the start of the transaction when no savepoint is supplied.
    pub fn has_pending_changes(&self, tx: &Transaction, since: Option<&[u8]>) -> Result<bool> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let (sequence, effect_count) = match since {
            Some(name) => {
                let read = entry.read_state();
                let points = read.savepoints.as_deref().ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
                let index = points.named_point(name).ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
                let point = &points.boundaries[&index];
                (point.sequence, point.effect_count)
            }
            None => (0, 0),
        };
        let all_rows_undone = entry.visibility.with_undo_ranges(|undo| {
            undo.range(..entry.current_sequence())
                .next_back()
                .is_some_and(|(&after, &through)| {
                    after <= sequence && through >= entry.current_sequence()
                })
        });
        Ok((sequence < entry.current_sequence() && !all_rows_undone)
            || entry
                .workspace()
                .effects
                .as_deref()
                .is_some_and(|effects| effects.len() > effect_count))
    }

    fn set_named_savepoint(&self, tx: &Transaction, name: &[u8], replace: bool) -> Result<()> {
        validate_savepoint_name(name)?;
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if !replace
            && state.transactions[&tx.id]
                .read_state()
                .savepoints
                .as_deref()
                .is_some_and(|points| points.named_point(name).is_some())
        {
            return Ok(());
        }
        self.create_savepoint(&state, tx, Some(name)).map(|_| ())
    }

    pub fn rollback_to_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let index = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            read.savepoints
                .as_deref()
                .and_then(|points| points.named_point(name))
                .ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?
        };
        self.rollback_to_locked(tx, index, false)
    }

    pub fn release_savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read
            .savepoints
            .as_deref_mut()
            .ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
        let index = points.named_point(name).ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
        points
            .boundaries
            .retain(|id, point| *id < index || point.name.is_none());
        Ok(())
    }

    fn create_savepoint(
        &self,
        state: &State,
        tx: &Transaction,
        name: Option<&[u8]>,
    ) -> Result<Savepoint> {
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read.savepoints.get_or_insert_with(Default::default);
        let index = points.view_clock.checked_add(1).ok_or(Error::Exhausted)?;
        if let Some(previous) = name.and_then(|name| points.named_point(name)) {
            points.boundaries.remove(&previous);
        }
        points.view_clock = index;
        points.boundaries.insert(
            index,
            SavepointEntry {
                sequence: entry.current_sequence(),
                row_lock_count: state
                    .live
                    .locks_by_transaction
                    .get(&tx.id)
                    .map_or(0, Vec::len),
                object_lock_count: state
                    .live
                    .transient_object_locks
                    .get(&tx.id)
                    .map_or(0, Vec::len),
                effect_count: entry
                    .workspace()
                    .effects
                    .as_deref()
                    .map_or(0, log::EffectBatch::len),
                name: name.map(Box::from),
            },
        );
        Ok(Savepoint {
            owner: Arc::clone(&self.reader.owner),
            tx: tx.id,
            index,
        })
    }

    pub fn rollback_to(&self, tx: &Transaction, point: &Savepoint) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        self.reader.check_owner(&point.owner)?;
        if point.tx != tx.id {
            return Err(TxFailure::InvalidSavepoint.into());
        }
        let _operation = self.lock_active_operation(tx)?;
        self.rollback_to_locked(tx, point.index, false)
    }

    fn rollback_to_locked(&self, tx: &Transaction, index: u64, release: bool) -> Result<()> {
        let (
            part,
            after,
            through,
            row_lock_count,
            object_lock_count,
            effect_count,
            next_view_clock,
        ) = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            let point = read
                .savepoints
                .as_deref()
                .and_then(|points| points.boundaries.get(&index))
                .ok_or(if release {
                    Error::InvalidStatement
                } else {
                    Error::Outcome(TxFailure::InvalidSavepoint)
                })?;
            let next_view_clock = read.view_clock().checked_add(1).ok_or(Error::Exhausted)?;
            (
                state.last_part(tx.id),
                point.sequence,
                entry.current_sequence(),
                point.row_lock_count,
                point.object_lock_count,
                point.effect_count,
                next_view_clock,
            )
        };
        let (part, apply) = if after == through {
            // A rollback with no row changes leaves the current durable part.
            (None, None)
        } else {
            self.flush_buffered_redo(tx.id)?;
            let part = part.checked_add(1).ok_or(Error::Exhausted)?;
            let apply = self.append(self.encode_log(tx.id, part, Event::Undo { after, through })?)?;
            (Some(part), Some(apply))
        };
        let mut state = self.reader.state.write().unwrap();
        if let Some(receipt) = &apply {
            state.include_wal_change(receipt.position().scn);
            state.transactions.records.mark(tx.id);
        }
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if after < through {
            entry.undo(after, through);
        }
        if let Some(part) = part {
            entry.part = part;
        }
        let discarded_effects = entry
            .workspace()
            .effects
            .as_ref()
            .is_some_and(|effects| effects.len() > effect_count);
        if effect_count == 0 {
            entry.workspace_mut().effects = None;
        } else {
            Arc::get_mut(entry.workspace_mut().effects.as_mut().unwrap())
                .unwrap()
                .truncate(effect_count);
        }
        if discarded_effects {
            entry.workspace_mut().snapshot_holds.retain(|(index, _)| *index < effect_count);
        }
        // Views issued after the target inherit at least its clock. Views
        // issued after this rollback use a new clock outside the invalid range.
        let mut read = entry.read_state();
        let points = read.savepoints.as_deref_mut().unwrap();
        insert_range(&mut points.invalid_views, index - 1, points.view_clock);
        points.view_clock = next_view_clock;
        points.scopes.retain(|&scope| scope < index);
        points
            .boundaries
            .retain(|id, _| *id < index || (!release && *id == index));
        drop(read);
        if discarded_effects {
            state
                .live
                .tablet_write_reservations
                .retain(|_, reservation| {
                    reservation.owner != tx.id
                        || reservation
                            .first_effect
                            .is_none_or(|first| first < effect_count)
                });
        }
        let released_object_locks =
            if let Some(locks) = state.live.transient_object_locks.get_mut(&tx.id) {
                let released = locks.len() > object_lock_count;
                locks.truncate(object_lock_count);
                if locks.is_empty() {
                    state.live.transient_object_locks.remove(&tx.id);
                }
                released
            } else {
                false
            };
        let released_locks = state.release_row_locks(tx.id, row_lock_count);
        if after < through || released_locks || released_object_locks || discarded_effects {
            state.live.lock_waits.notify_release(tx.id);
        }
        drop(state);
        match apply {
            Some(apply) => self.check_append(apply.mark_applied()),
            None => Ok(()),
        }
    }
}
