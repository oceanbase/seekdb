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

//! AFTER events belonging to one statement, including its referential
//! actions. Cascades append to the same FIFO. SQL called by a user trigger
//! executes its own statement with a separate queue.
use super::{
    AfterRow, DeferredChecks, Relation, StatementEvents, Target, TransitionTables, TriggerEvent,
    Writer,
};
use crate::rows::{
    references::{Action, DeferredReference, References, RowCheck},
    Access,
};
use crate::write::ModifyTarget;
use std::{collections::VecDeque, mem, sync::Arc};

pub(crate) enum RowEvent {
    Trigger(Relation, AfterRow),
    Reference(Box<Action>),
    DeferredReference {
        name: Arc<str>,
        constraint: catalog::Oid,
        relation: catalog::Oid,
        check: DeferredReference,
    },
    Check(Box<RowCheck>),
    Recheck(Box<crate::rows::IndexRecheck>),
}

impl RowEvent {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Trigger(table, row) => table
                .triggers()
                .iter()
                .find(|t| t.oid == row.trigger)
                .expect("event belongs to its trigger descriptor")
                .name
                .as_str(),
            Self::Reference(action) => &action.name,
            Self::DeferredReference { name, .. } => name,
            Self::Check(check) => &check.name,
            Self::Recheck(check) => check.name(),
        }
    }
}

impl StatementEvents {
    pub(in crate::session) fn bind(
        &self,
        writer: &mut Writer<'_>,
        table: &Relation,
    ) -> error::Result<()> {
        for event in self.ordered(false) {
            writer.transitions.bind(table, table, event)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::session) struct AfterQueue {
    probes: References,
    events: VecDeque<Event>,
    batches: Vec<Batch>,
    streaming: Option<Vec<usize>>,
}

enum Event {
    Trigger(Option<usize>, Relation, AfterRow),
    Reference(Box<Action>),
    Check(Box<RowCheck>),
    Recheck(Box<crate::rows::IndexRecheck>),
    Statement { index: usize, generation: usize },
}

/// At most one open transition set per target and event. A statement
/// event for a growing set moves to the end of the queue each time a
/// cascade writes that target. Older entries become cheap no-ops.
struct Batch {
    target: ModifyTarget<Relation>,
    event: TriggerEvent,
    transitions: TransitionTables,
    actor: catalog::Oid,
    assigned: Vec<u64>,
    closed: bool,
    generation: usize,
}

impl AfterQueue {
    pub(in crate::session) fn collect(
        &mut self,
        writer: &mut Writer<'_>,
        pending: &mut DeferredChecks,
    ) {
        pending.append(mem::take(&mut writer.trigger_checks));
        self.probes.append(writer.take_references());
    }

    fn open(
        &mut self,
        target: Target<'_>,
        event: TriggerEvent,
        actor: catalog::Oid,
        assigned: Vec<u64>,
        transitions: TransitionTables,
    ) -> usize {
        let index = self.batches.len();
        self.batches.push(Batch {
            target: match target {
                Target::Table(t) => ModifyTarget::Table(t.clone()),
                Target::View(v) => ModifyTarget::View(v.clone()),
            },
            event,
            actor,
            assigned,
            transitions,
            closed: false,
            generation: 0,
        });
        index
    }

    pub(in crate::session) fn has_batches(&self) -> bool {
        !self.batches.is_empty()
    }

    /// A producer with RETURNING reaches end-of-input only after its last
    /// row has passed through every streaming consumer.
    pub(in crate::session) fn streaming<T>(
        &mut self,
        run: impl FnOnce(&mut Self) -> error::Result<T>,
    ) -> error::Result<T> {
        self.streaming = Some(Vec::new());
        let result = run(self);
        for index in self.streaming.take().unwrap_or_default() {
            self.schedule(index);
        }
        result
    }

    fn schedule(&mut self, index: usize) {
        if let Some(stream) = &mut self.streaming {
            if !stream.contains(&index) {
                stream.push(index);
            }
            return;
        }
        let batch = &mut self.batches[index];
        batch.generation += 1;
        self.events.push_back(Event::Statement {
            index,
            generation: batch.generation,
        });
    }

    fn batch(&self, target: Target<'_>, event: TriggerEvent) -> Option<usize> {
        self.batches
            .iter()
            .rposition(|b| !b.closed && b.event == event && b.target.target().oid() == target.oid())
    }

    /// Register all operations before running the producer. Even a zero-row
    /// write participates in statement triggers. CTEs and their consumers
    /// share the same BEFORE flag and transition sets for each operation.
    pub(in crate::session) fn begin(
        &mut self,
        writer: &Writer<'_>,
        target: Target<'_>,
        events: &StatementEvents,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        for event in events.ordered(true) {
            if self.batch(target, event).is_none() {
                let actor = catalog::Oid(writer.session.execution_settings().current_role());
                self.open(
                    target,
                    event,
                    actor,
                    events.updated.clone(),
                    TransitionTables::default(),
                );
                writer.session.fire_statement(
                    writer,
                    target,
                    event,
                    true,
                    &events.updated,
                    pending,
                )?;
            }
        }
        Ok(())
    }

    /// Every producer, including a referential action, must split deferred
    /// checks from runnable AFTER events before any of them can fire.
    fn queue_rows(
        &mut self,
        writer: &mut Writer<'_>,
        target: Target<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        self.collect(writer, pending);
        let usage = &writer.session.pending_relations;
        let mut snapshot = None;
        for row in writer.after_rows.drain(..) {
            // Choose the queue only after all row events, including
            // internal checks, have been ordered by trigger name.
            let immediate = match row {
                RowEvent::DeferredReference {
                    relation,
                    constraint,
                    check,
                    ..
                } => {
                    pending.record_reference(usage, constraint, relation, check);
                    continue;
                }
                RowEvent::Trigger(ref table, r) if let Some(constraint) = r.deferred => {
                    pending.record_trigger(usage, table.oid(), constraint, r);
                    continue;
                }
                RowEvent::Recheck(check) if check.deferred() => {
                    let current = match snapshot.as_ref() {
                        Some(snapshot) => snapshot,
                        None => snapshot.insert(writer.engine.catalog_snapshot(writer.tx)?),
                    };
                    let conflict = check.conflict(writer.engine, current)?;
                    pending.record_index(usage, check, conflict);
                    continue;
                }
                RowEvent::Trigger(table, row) => {
                    Event::Trigger(self.batch(target, row.event), table, row)
                }
                RowEvent::Reference(action) => Event::Reference(action),
                RowEvent::Check(check) => Event::Check(check),
                RowEvent::Recheck(check) => Event::Recheck(check),
            };
            self.events.push_back(immediate);
        }
        Ok(())
    }

    pub(in crate::session) fn submit(
        &mut self,
        writer: &mut Writer<'_>,
        target: Target<'_>,
        events: &StatementEvents,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        self.queue_rows(writer, target, pending)?;
        for event in events.ordered(false) {
            let index = self
                .batch(target, event)
                .ok_or_else(sql_error::invalid_row)?;
            let batch = &mut self.batches[index];
            batch
                .transitions
                .append(writer.transitions.take_event(event));
            batch.assigned.clone_from(&events.updated);
            self.schedule(index);
        }
        Ok(())
    }

    pub(in crate::session) fn finish(
        mut self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        let session = writer.session;
        let catalog = access.instance.catalog()?;
        if !self
            .events
            .iter()
            .any(|entry| matches!(entry, Event::Reference(_)))
        {
            mem::take(&mut self.probes).validate(catalog, writer, pending)?;
        }
        while let Some(event) = self.events.pop_front() {
            match event {
                Event::Recheck(check) => {
                    session.in_trigger(|| check.validate(&session.instance, writer.tx))?;
                }
                Event::Check(check) => {
                    session.in_trigger(|| check.validate(catalog, writer, pending))?;
                }
                Event::Reference(action) => {
                    session.in_trigger(|| self.apply(access, writer, *action, pending))?;
                }
                Event::Trigger(index, table, row) => {
                    let tables = if let Some(index) = index {
                        let batch = &mut self.batches[index];
                        if table.triggers().iter().any(|t| {
                            t.oid == row.trigger && (t.old_table.is_some() || t.new_table.is_some())
                        }) {
                            // A function may retain its transition relation for
                            // nested queries. Further writes need a new set.
                            batch.closed = true;
                        }
                        &batch.transitions
                    } else {
                        &writer.transitions
                    };
                    row.fire(session, writer.tx, pending, &table, tables)?;
                }
                Event::Statement { index, generation } => {
                    let batch = &mut self.batches[index];
                    if batch.generation != generation {
                        continue;
                    }
                    batch.closed = true;
                    let mut statement = writer.nested();
                    statement.transitions = mem::take(&mut batch.transitions);
                    session.with_execution_role(writer.tx, batch.actor, || {
                        session.fire_statement(
                            &statement,
                            batch.target.target(),
                            batch.event,
                            false,
                            &batch.assigned,
                            pending,
                        )
                    })?;
                }
            }
        }
        self.probes.validate(catalog, writer, pending)
    }

    fn apply(
        &mut self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        action: Action,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        let catalog = access.instance.catalog()?;
        let snapshot = writer.engine.catalog_snapshot(writer.tx)?;
        let mut nested = writer.nested();
        let Some(event) = action.event() else {
            let child = catalog.key_relation(&snapshot, action.child())?;
            return action.apply(writer, &mut nested.direct(), catalog, &snapshot, &child);
        };
        let (table, actor) = catalog
            .resolver(&snapshot)
            .with_search_path(access.path)
            .referential_target(action.child())?;
        let session = writer.session;
        let _active = session.use_relation(table.oid());
        session.with_execution_role(writer.tx, actor, || {
            let existing = self.batch(Target::Table(&table), event);
            let assigned = action.assigned_columns();
            let index = if let Some(index) = existing {
                let batch = &mut self.batches[index];
                nested.transitions = mem::take(&mut batch.transitions);
                batch.assigned.clone_from(&assigned);
                batch.actor = actor;
                index
            } else {
                self.open(
                    Target::Table(&table),
                    event,
                    actor,
                    assigned.clone(),
                    TransitionTables::default(),
                )
            };
            nested.prepare_references(catalog, &table)?;
            nested.transitions.bind(&table, &table, event)?;
            for mut rule in
                session.prepare_row_actions(access, &mut nested, &table, event, false)?
            {
                session.run_row_rule(access, writer, pending, &mut rule, |rows| {
                    action.apply(writer, rows, catalog, &snapshot, &table)
                })?;
            }
            if existing.is_none() {
                session.fire_statement(
                    &nested,
                    Target::Table(&table),
                    event,
                    true,
                    &assigned,
                    pending,
                )?;
            }
            action.apply(writer, &mut nested.direct(), catalog, &snapshot, &table)?;
            self.queue_rows(&mut nested, Target::Table(&table), pending)?;
            self.batches[index].transitions = nested.transitions;
            self.schedule(index);
            Ok(())
        })
    }
}
