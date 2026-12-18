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
    Access,
    references::{Action, References, RowCheck},
};
use std::{collections::VecDeque, mem};

pub(crate) enum RowEvent {
    Trigger(Relation, AfterRow),
    Reference(Box<Action>),
    Check(Box<RowCheck>),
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
            Self::Check(check) => &check.name,
        }
    }
}

impl StatementEvents {
    fn after(&self) -> impl Iterator<Item = TriggerEvent> + '_ {
        use TriggerEvent::*;
        [Delete, Update, Insert]
            .into_iter()
            .filter(|&e| self.mask & e as i64 != 0)
    }

    pub(in crate::session) fn bind(
        &self,
        writer: &mut Writer<'_>,
        table: &Relation,
    ) -> error::Result<()> {
        for event in self.after() {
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
}

enum Event {
    Row(Option<usize>, RowEvent),
    Statement { index: usize, generation: usize },
}

/// At most one open transition set per target and event. A statement
/// event for a growing set moves to the end of the queue each time a
/// cascade writes that target. Older entries become cheap no-ops.
struct Batch {
    table: Relation,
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
        table: &Relation,
        event: TriggerEvent,
        actor: catalog::Oid,
        assigned: Vec<u64>,
        transitions: TransitionTables,
    ) -> usize {
        let index = self.batches.len();
        self.batches.push(Batch {
            table: table.clone(),
            event,
            actor,
            assigned,
            transitions,
            closed: false,
            generation: 0,
        });
        index
    }

    fn schedule(&mut self, index: usize) {
        let batch = &mut self.batches[index];
        batch.generation += 1;
        self.events.push_back(Event::Statement {
            index,
            generation: batch.generation,
        });
    }

    pub(in crate::session) fn finish(
        mut self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        target: Target<'_>,
        events: &StatementEvents,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        self.collect(writer, pending);
        let session = writer.session;
        let catalog = access.instance.catalog()?;
        if writer
            .after_rows
            .iter()
            .all(|r| matches!(r, RowEvent::Trigger(..)))
        {
            self.probes.validate(catalog, writer, pending)?;
            pending.finish_indexes(session, &session.instance, writer.tx)?;
            for row in writer.after_rows.drain(..) {
                if let RowEvent::Trigger(table, row) = row {
                    row.fire(session, writer.tx, pending, &table, &writer.transitions)?;
                }
            }
            return events.fire(writer, target, false, pending);
        }

        let Target::Table(root) = target else {
            return Err(sql_error::invalid_row());
        };
        let actor = catalog::Oid(session.execution_settings().current_role());
        for event in events.after() {
            self.open(
                root,
                event,
                actor,
                events.updated.clone(),
                writer.transitions.take_event(event),
            );
        }
        for row in writer.after_rows.drain(..) {
            let group = match &row {
                RowEvent::Trigger(_, r) => self.batches.iter().position(|b| b.event == r.event),
                RowEvent::Reference(_) | RowEvent::Check(_) => None,
            };
            self.events.push_back(Event::Row(group, row));
        }
        for index in 0..self.batches.len() {
            self.schedule(index);
        }
        while let Some(event) = self.events.pop_front() {
            match event {
                Event::Row(_, RowEvent::Check(check)) => {
                    session.in_trigger(|| check.validate(catalog, writer, pending))?;
                }
                Event::Row(_, RowEvent::Reference(action)) => {
                    session.in_trigger(|| self.apply(access, writer, *action, pending))?;
                }
                Event::Row(index, RowEvent::Trigger(table, row)) => {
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
                            Target::Table(&batch.table),
                            batch.event,
                            false,
                            &batch.assigned,
                            pending,
                        )
                    })?;
                }
            }
        }
        self.probes.validate(catalog, writer, pending)?;
        pending.finish_indexes(session, &session.instance, writer.tx)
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
            return action.apply(&mut nested, catalog, &snapshot, &child);
        };
        let (table, actor) = catalog
            .resolver(&snapshot)
            .with_search_path(access.path)
            .referential_target(action.child())?;
        let session = writer.session;
        let _active = session.use_relation(table.oid());
        session.with_execution_role(writer.tx, actor, || {
            let existing = self
                .batches
                .iter()
                .rposition(|b| !b.closed && b.table.oid() == table.oid() && b.event == event);
            let assigned = action.assigned_columns();
            let index = if let Some(index) = existing {
                let batch = &mut self.batches[index];
                nested.transitions = mem::take(&mut batch.transitions);
                batch.assigned.clone_from(&assigned);
                batch.actor = actor;
                index
            } else {
                self.open(
                    &table,
                    event,
                    actor,
                    assigned.clone(),
                    TransitionTables::default(),
                )
            };
            nested.prepare_references(catalog, &table)?;
            nested.transitions.bind(&table, &table, event)?;
            session.prepare_row_actions(access, &mut nested, &table, event, None)?;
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
            action.apply(&mut nested, catalog, &snapshot, &table)?;
            self.collect(&mut nested, pending);
            self.batches[index].transitions = nested.transitions;
            self.events.extend(
                nested
                    .after_rows
                    .into_iter()
                    .map(|row| Event::Row(Some(index), row)),
            );
            self.schedule(index);
            Ok(())
        })
    }
}
