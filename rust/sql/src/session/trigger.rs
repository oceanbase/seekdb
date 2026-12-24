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

//! Statement scheduling and row chaining share one invocation contract.
//! The PL adapter owns its variables and never sees an event queue.
mod after;
mod condition;
pub(crate) mod native;
mod transition;
use super::Session;
use crate::rows::{DeferredChecks, Writer};
pub(super) use after::AfterQueue;
pub(crate) use after::RowEvent;
use catalog::{Relation, TriggerDescriptor, TriggerEvent, TriggerProgram, TriggerTiming};
pub(super) use condition::Conditions;
use engine::Transaction;
use std::borrow::Cow;
use std::sync::Arc;
pub(crate) use transition::TransitionTables;
use values::ScalarValue;

/// The function receives the logical row type of its target. A view
/// never acquires a heap descriptor just to construct OLD and NEW.
#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Table(&'a Relation),
    View(&'a Arc<crate::write::TriggerView>),
}

impl crate::write::ModifyTarget<Relation> {
    pub(super) fn target(&self) -> Target<'_> {
        match self {
            Self::Table(table) => Target::Table(table),
            Self::View(view) => Target::View(view),
        }
    }
}

impl<'a> Target<'a> {
    pub(super) fn oid(self) -> catalog::Oid {
        match self {
            Self::Table(t) => t.oid(),
            Self::View(v) => v.metadata.id,
        }
    }

    pub(super) fn name(self) -> &'a str {
        match self {
            Self::Table(t) => &t.name,
            Self::View(v) => &v.name,
        }
    }

    pub(super) fn schema(self) -> error::Result<&'a str> {
        match self {
            Self::Table(t) => Ok(&t.schema_name),
            Self::View(v) => Ok(std::str::from_utf8(&v.metadata.schema)?),
        }
    }

    pub(super) fn columns(self) -> &'a [catalog_types::Column] {
        match self {
            Self::Table(t) => t.codec().columns(),
            Self::View(v) => &v.metadata.columns,
        }
    }

    pub(super) fn triggers(self) -> &'a [TriggerDescriptor] {
        match self {
            Self::Table(t) => t.triggers(),
            Self::View(v) => &v.triggers,
        }
    }
}

/// The set of statement triggers is determined by the planned actions,
/// even for actions which match no rows. AFTER uses the reverse event
/// order, preserving name order within each event.
#[derive(Default)]
pub(super) struct StatementEvents {
    mask: i64,
    updated: Vec<u64>,
}

impl StatementEvents {
    pub(super) fn single(event: TriggerEvent) -> Self {
        Self {
            mask: event as i64,
            updated: Vec::new(),
        }
    }

    pub(super) fn update_columns(updated: Vec<u64>) -> Self {
        Self { mask: TriggerEvent::Update as i64, updated }
    }

    pub(super) fn rule_update(target: Target<'_>, rule: &crate::rows::KeyUpdate) -> Self {
        Self {
            mask: TriggerEvent::Update as i64,
            updated: rule.fields.iter().map(|(slot, _)| target.columns()[*slot].id).collect(),
        }
    }

    pub fn include(
        &mut self,
        target: Target<'_>,
        operation: &physical_plan::write::WriteOperation,
    ) {
        use physical_plan::write::WriteOperation;
        let event = match operation {
            WriteOperation::Insert { .. } => TriggerEvent::Insert,
            WriteOperation::Delete(_) => TriggerEvent::Delete,
            WriteOperation::Update { assignments, .. } => {
                for assignment in assignments {
                    let id = target.columns()[assignment.slot.0].id;
                    if !self.updated.contains(&id) {
                        self.updated.push(id);
                    }
                }
                TriggerEvent::Update
            }
        };
        self.mask |= event as i64;
    }

    fn ordered(&self, before: bool) -> impl Iterator<Item = TriggerEvent> + '_ {
        use TriggerEvent::*;
        let order = if before {
            [Insert, Update, Delete]
        } else {
            [Delete, Update, Insert]
        };
        order
            .into_iter()
            .filter(|&event| self.mask & event as i64 != 0)
    }
}

pub(super) struct Call<'a> {
    pub table: Target<'a>,
    pub relations: Vec<crate::rows::CommonRows>,
    pub trigger: &'a TriggerDescriptor,
    pub event: TriggerEvent,
    pub assigned: &'a [u64],
    pub old: Option<&'a [ScalarValue]>,
    pub new: Option<&'a [ScalarValue]>,
}

pub(super) enum Returned {
    Null,
    Old,
    New,
    Tuple(Vec<ScalarValue>),
}

impl Session {
    pub(crate) fn is_replica(&self) -> bool {
        matches!(self.settings.get(variables::Key::SessionReplicationRole),
            Some(variables::Value::Text(role)) if role == "replica")
    }

    /// Count only the trigger function itself. A SECURITY INVOKER function
    /// inherits the effective identity at the time the event was queued.
    fn invoke_trigger(
        &self,
        tx: &Transaction,
        call: Call<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<Returned> {
        let _active = self.use_relation(call.table.oid());
        let actor = call
            .trigger
            .definer
            .unwrap_or_else(|| catalog::Oid(self.execution_settings().current_role()));
        self.with_execution_role(tx, actor, || {
            self.in_trigger(|| match &call.trigger.program {
                TriggerProgram::Native { library, symbol } => self.native_trigger(tx, library, symbol, &call),
                _ => self.execute_trigger_function(tx, call, pending),
            })
        })
    }

    fn in_trigger<T>(&self, call: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        let depth = self.trigger_depth.get();
        self.trigger_depth.set(depth + 1);
        let result = call();
        self.trigger_depth.set(depth);
        result
    }

    /// A BEFORE or INSTEAD OF chain passes each resulting NEW to its
    /// successor. OLD is always the unmodified input to the command.
    pub(crate) fn trigger_row<'a>(
        &self,
        tx: &Transaction,
        table: Target<'_>,
        insert_root: Option<&Relation>,
        old: Option<&'a [ScalarValue]>,
        new: Option<&'a [ScalarValue]>,
        assigned: &[u64],
        pending: &mut DeferredChecks,
    ) -> error::Result<Option<Cow<'a, [ScalarValue]>>> {
        let (event, input) = match (old, new) {
            (Some(_), Some(row)) => (TriggerEvent::Update, row),
            (Some(row), None) => (TriggerEvent::Delete, row),
            (None, Some(row)) => (TriggerEvent::Insert, row),
            (None, None) => return Err(sql_error::invalid_row()),
        };
        let mut candidate = Cow::Borrowed(input);
        let timing = match table {
            Target::Table(_) => TriggerTiming::Before,
            Target::View(_) => TriggerTiming::InsteadOf,
        };
        let mut triggers = table
            .triggers()
            .iter()
            .filter(|t| {
                t.row_level()
                    && t.fires_on(event)
                    && t.timing() == timing
                    && t.mode.enabled(self.is_replica())
                    && t.matches_columns(event, assigned)
            })
            .peekable();
        if triggers.peek().is_none() {
            return Ok(Some(candidate));
        }
        if new.is_some() && timing == TriggerTiming::Before {
            for (slot, column) in table.columns().iter().enumerate() {
                if column.generated {
                    candidate.to_mut()[slot] = ScalarValue::NULL;
                }
            }
        }
        for trigger in triggers {
            let current = new.map(|_| candidate.as_ref());
            if let Some(condition) = &trigger.condition {
                let Target::Table(relation) = table else {
                    return Err(catalog::Error::InvalidCatalog.into());
                };
                if !self.trigger_condition(tx, Some(relation), old, current, condition)? {
                    continue;
                }
            }
            if matches!(trigger.program, TriggerProgram::SuppressRedundantUpdates) {
                if old == current {
                    return Ok(None);
                }
                continue;
            }
            let call = Call {
                table,
                relations: Vec::new(),
                trigger,
                event,
                assigned,
                old,
                new: current,
            };
            match self.invoke_trigger(tx, call, pending)? {
                Returned::Null => return Ok(None),
                Returned::New if new.is_none() => return Ok(None),
                Returned::New => {}
                Returned::Old => {
                    let Some(original) = old else { return Ok(None) };
                    candidate = Cow::Borrowed(original);
                }
                // DELETE uses the returned tuple only as a proceed/skip flag.
                Returned::Tuple(row) if new.is_some() => candidate = Cow::Owned(row),
                Returned::Tuple(_) => {}
            }
            // UPDATE recomputes generated columns after the BEFORE chain.
            // Virtual values never have a stored slot to carry between triggers.
            if let Target::Table(relation) = table {
                if new.is_some() && (event == TriggerEvent::Update || !relation.virtual_columns().is_empty()) {
                    for (slot, column) in table.columns().iter().enumerate() {
                        if column.generated && (event == TriggerEvent::Update
                            || relation.virtual_columns().expression(column.id).is_some())
                        {
                            candidate.to_mut()[slot] = ScalarValue::NULL;
                        }
                    }
                }
            }
            if let Some(root) = insert_root.filter(|_| trigger.inherited) {
                let Target::Table(leaf) = table else {
                    return Err(sql_error::invalid_row());
                };
                let image = leaf.parent_values(&candidate)?;
                if !root
                    .route(&image)
                    .is_ok_and(|dest| dest.oid() == leaf.oid())
                {
                    let mut error = sql_error::Diagnostic::error(
                        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported",
                    );
                    error.detail = Some(format!(
                        r#"Before executing trigger "{}", the row was to be in partition "{}.{}"."#,
                        trigger.name, leaf.schema_name, leaf.name,
                    ));
                    return Err(error.into());
                }
            }
        }
        Ok(Some(candidate))
    }

    pub(super) fn fire_statement(
        &self,
        writer: &Writer<'_>,
        table: Target<'_>,
        event: TriggerEvent,
        before: bool,
        assigned: &[u64],
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        let timing = if before {
            TriggerTiming::Before
        } else {
            TriggerTiming::After
        };
        for trigger in table.triggers().iter().filter(|t| {
            !t.row_level()
                && t.mode.enabled(self.is_replica())
                && t.timing() == timing
                && t.fires_on(event)
                && t.matches_columns(event, assigned)
        }) {
            if let Some(condition) = &trigger.condition {
                if !self.trigger_condition(writer.tx, None, None, None, condition)? {
                    continue;
                }
            }
            self.invoke_trigger(
                writer.tx,
                Call {
                    table,
                    relations: writer.transitions.bindings(event, trigger)?,
                    trigger,
                    event,
                    assigned,
                    old: None,
                    new: None,
                },
                pending,
            )?;
        }
        Ok(())
    }

    pub(super) fn fire_truncate(
        &self,
        tx: &Transaction,
        oid: catalog::Oid,
        before: bool,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let table = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path())
            .cascade_target(oid)?;
        let event = TriggerEvent::Truncate;
        for trigger in table.statement_triggers(event, before) {
            if !trigger.mode.enabled(self.is_replica()) {
                continue;
            }
            if let Some(condition) = &trigger.condition {
                if !self.trigger_condition(tx, None, None, None, condition)? {
                    continue;
                }
            }
            self.invoke_trigger(
                tx,
                Call {
                    table: Target::Table(&table),
                    relations: Vec::new(),
                    trigger,
                    event,
                    assigned: &[],
                    old: None,
                    new: None,
                },
                pending,
            )?;
        }
        Ok(())
    }
}

/// Freeze the event and its caller. Deferred execution resolves the trigger
/// by OID again so DROP, RENAME and function replacements take effect.
pub(crate) struct AfterRow {
    constraint: catalog::Oid,
    timing: catalog::ConstraintTiming,
    actor: catalog::Oid,
    event: TriggerEvent,
    _event_memory: executor::Reservation,
    images: Arc<AfterImages>,
    trigger: catalog::Oid,
}

struct AfterImages {
    _memory: executor::Reservation,
    _captured: transition::Captured,
    assigned: Option<Box<[u64]>>,
    old: Option<Box<[ScalarValue]>>,
    new: Option<Box<[ScalarValue]>>,
}

impl AfterRow {
    pub(crate) fn fire(
        &self,
        session: &Session,
        tx: &Transaction,
        checks: &mut DeferredChecks,
        table: &Relation,
        tables: &TransitionTables,
    ) -> error::Result<()> {
        let Some(trigger) = table.triggers().iter().find(|t| t.oid == self.trigger) else {
            // DROP TRIGGER cancels outstanding events for this identity.
            return Ok(());
        };
        let call = Call {
            table: Target::Table(table),
            relations: tables.bindings(self.event, trigger)?,
            trigger,
            event: self.event,
            assigned: self.images.assigned.as_deref().unwrap_or_default(),
            old: self.images.old.as_deref(),
            new: self.images.new.as_deref(),
        };
        session.with_execution_role(tx, self.actor, || session.invoke_trigger(tx, call, checks))?;
        Ok(())
    }
}

pub(crate) enum Modification {
    BeforeTrigger,
    Update,
    Delete,
}

impl Writer<'_> {
    pub(crate) fn same_command(&self) -> bool {
        self.nested_command == self.session.nested_command.get()
    }

    /// A nested command may have replaced this exact tuple while we
    /// were evaluating a row expression or a BEFORE trigger. Reusing the
    /// old version would update stale index entries or revive a deleted row.
    pub(crate) fn check_reentry(
        &self,
        leaf: &Relation,
        old: &[ScalarValue],
        operation: Modification,
    ) -> error::Result<()> {
        self.check_reentry_since(leaf, old, operation, self.snapshot)
    }

    pub(crate) fn check_reentry_since(
        &self,
        leaf: &Relation,
        old: &[ScalarValue],
        operation: Modification,
        snapshot: &engine::Snapshot,
    ) -> error::Result<()> {
        if self.same_command() {
            return Ok(());
        }
        let key = row_store::row_key(leaf.codec(), old)?;
        if snapshot.changed_by_owner(leaf.leaf()?.base.tablet, &key)? {
            let action = match operation {
                // PostgreSQL fetches the tuple for update before either
                // BEFORE UPDATE or BEFORE DELETE can inspect it.
                Modification::BeforeTrigger => "updated",
                _ if self.merge => "updated or deleted",
                Modification::Update => "updated",
                Modification::Delete => "deleted",
            };
            let mut error = sql_error::Diagnostic::error(
                sql_error::SqlState::TRIGGERED_DATA_CHANGE_VIOLATION,
                format!("tuple to be {action} was already modified by an operation triggered by the current command"),
            );
            error.hint = Some("Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows.".into());
            return Err(error.into());
        }
        Ok(())
    }

    /// Evaluate WHEN against the final row before queueing. A subsequent
    /// change to the database cannot retroactively change the decision.
    pub(crate) fn queue_after_row(
        &mut self,
        leaf: &Relation,
        event: TriggerEvent,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
        assigned: &[u64],
        captured: transition::Captured,
    ) -> error::Result<()> {
        let start = self.after_rows.len();
        self.queue_references();
        let has_actions = self.after_rows.len() != start;
        if !leaf.has_triggers() {
            if has_actions {
                RowEvent::sort_by_name(&mut self.after_rows[start..]);
            }
            return Ok(());
        }
        let assigned = leaf.leaf_ids(assigned)?;
        let mut images = None;
        for trigger in leaf.row_triggers(event) {
            if trigger.timing() != TriggerTiming::After
                || !trigger.mode.enabled(self.session.is_replica())
                || !trigger.matches_columns(event, &assigned)
            {
                continue;
            }
            if let Some(condition) = &trigger.condition {
                if !self
                    .session
                    .trigger_condition(self.tx, Some(leaf), old, new, condition)?
                {
                    continue;
                }
            }
            // The trigger's function can be replaced before deferred execution.
            // Freeze images and updated columns once for all qualifying triggers.
            if images.is_none() {
                let mut memory = self.session.memory.reserve();
                for (row, shared) in [(old, &captured.old), (new, &captured.new)] {
                    let Some(row) = row else { continue };
                    memory.grow(std::mem::size_of_val(row))?;
                    if shared.is_none() {
                        for value in row {
                            memory.grow(value.retained_payload_bytes())?;
                        }
                    }
                }
                memory.grow(std::mem::size_of_val(assigned.as_ref()))?;
                images = Some(Arc::new(AfterImages {
                    _memory: memory,
                    _captured: captured.clone(),
                    old: old.map(Box::from),
                    new: new.map(Box::from),
                    assigned: (event == TriggerEvent::Update && !assigned.is_empty())
                        .then(|| Box::from(assigned.as_ref())),
                }));
            }
            let mut event_memory = self.session.memory.reserve();
            event_memory.grow(std::mem::size_of::<RowEvent>())?;
            let row = AfterRow {
                constraint: trigger.constraint,
                timing: trigger.constraint_timing,
                actor: catalog::Oid(self.session.execution_settings().current_role()),
                event,
                _event_memory: event_memory,
                images: images.as_ref().unwrap().clone(),
                trigger: trigger.oid,
            };
            self.after_rows.push(RowEvent::Trigger(leaf.clone(), row));
        }
        if has_actions {
            RowEvent::sort_by_name(&mut self.after_rows[start..]);
        }
        Ok(())
    }

    pub(crate) fn queue_references(&mut self) {
        self.after_rows.extend(self.references.take_events());
    }
}
