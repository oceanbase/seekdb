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

//! Deferred constraints fire in event order at the requested boundary.
//! Only affected foreign keys are probed. A full validation would also
//! reject pre-existing NOT VALID rows.
use super::references::DeferredReference;
use catalog::Oid;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
mod foreign;
mod queue;
use foreign::ReferenceBatch;
pub(crate) use queue::ConstraintEvents;

#[derive(Default)]
pub(crate) struct DeferredChecks {
    pub(crate) catalog_changed: bool,
    pub(crate) on_commit: Vec<(Oid, parser::OnCommit)>,
    savepoints: Vec<Savepoint>,
}

struct Savepoint {
    name: Vec<u8>,
    actions: usize,
    catalog_changed: bool,
    constraints: queue::Checkpoint,
}

struct Event {
    relation: Oid,
    constraint: Oid,
    check: Check,
}

enum Check {
    Trigger(crate::session::trigger::AfterRow),
    Reference(DeferredReference),
    Index {
        row: Box<super::IndexRecheck>,
        conflict: bool,
    },
}

impl DeferredChecks {
    pub(crate) fn append(&mut self, mut statement: Self) {
        self.catalog_changed |= statement.catalog_changed;
        self.on_commit.append(&mut statement.on_commit);
    }

    pub(crate) fn finish_command(&mut self, statement: Self, constraints: &ConstraintEvents) {
        self.append(statement);
        if self.savepoints.is_empty() {
            constraints.discard_done();
        }
    }

    pub(crate) fn savepoint(&mut self, name: &[u8], constraints: &ConstraintEvents) {
        self.savepoints.push(Savepoint {
            catalog_changed: self.catalog_changed,
            name: name.to_vec(),
            actions: self.on_commit.len(),
            constraints: constraints.checkpoint(),
        });
    }

    pub(crate) fn rollback_to(&mut self, name: &[u8], constraints: &ConstraintEvents) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s.name == name) {
            let point = &self.savepoints[i];
            constraints.restore(&point.constraints);
            self.catalog_changed = point.catalog_changed;
            self.on_commit.truncate(point.actions);
            self.savepoints.truncate(i + 1);
        }
    }

    pub(crate) fn release(&mut self, name: &[u8], constraints: &ConstraintEvents) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s.name == name) {
            self.savepoints.truncate(i);
            if self.savepoints.is_empty() {
                constraints.discard_done();
            }
        }
    }

    /// At commit every remaining constraint must fire, including those
    /// queued by a user function while validating foreign keys.
    pub(crate) fn validate(
        &self,
        session: &crate::Session,
        store: &crate::RowStore,
        tx: &engine::Transaction,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<(Oid, parser::OnCommit)>> {
        let mut extra = session.activity
            .constraints
            .validate_selected(session, store, tx, path, None, true)?;
        let mut actions = self.on_commit.clone();
        actions.append(&mut extra.on_commit);
        // Permit temporary catalog repairs, but never commit a dependency
        // graph that would fail validation at the next server start.
        if self.catalog_changed || extra.catalog_changed {
            let snapshot = store.engine().catalog_snapshot(tx)?;
            if let Err(error) = store.catalog()?.resolver(&snapshot).check_dependencies() {
                if !matches!(error, catalog::Error::InvalidCatalog) {
                    return Err(error.into());
                }
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    "cannot commit an inconsistent catalog dependency graph",
                )
                .into());
            }
        }
        Ok(actions)
    }
}

impl ConstraintEvents {
    pub(crate) fn record_reference(
        &self,
        constraint: Oid,
        relation: Oid,
        check: DeferredReference,
    ) {
        self.record(Event {
            relation,
            constraint,
            check: Check::Reference(check),
        });
    }

    pub(crate) fn record_trigger(
        &self,
        relation: Oid,
        constraint: Oid,
        row: crate::session::trigger::AfterRow,
    ) {
        self.record(Event {
            relation,
            constraint,
            check: Check::Trigger(row),
        });
    }

    pub(crate) fn record_index(&self, row: Box<super::IndexRecheck>, conflict: bool) {
        self.record(Event {
            relation: row.relation(),
            constraint: row.constraint(),
            check: Check::Index { row, conflict },
        });
    }

    pub(crate) fn validate_selected(
        &self,
        session: &crate::Session,
        store: &crate::RowStore,
        tx: &engine::Transaction,
        path: catalog::SearchPath<'_>,
        selected: Option<&BTreeSet<Oid>>,
        at_commit: bool,
    ) -> error::Result<DeferredChecks> {
        let mut generated = DeferredChecks::default();
        if !self.has_pending() {
            return Ok(generated);
        }
        let probe = session.cancellation_probe();
        let control = session.nested_control(tx, &probe)?;
        self.fire(selected, at_commit, |round| {
            Self::fire_round(session, store, tx, path, round, &control, &mut generated)
        })?;
        Ok(generated)
    }

    fn fire_round(
        session: &crate::Session,
        store: &crate::RowStore,
        tx: &engine::Transaction,
        path: catalog::SearchPath<'_>,
        round: &[(usize, Arc<Event>)],
        control: &executor::ExecContext<'_>,
        generated: &mut DeferredChecks,
    ) -> error::Result<()> {
        use std::collections::btree_map::Entry;
        let mut targets = BTreeMap::new();
        let transitions = crate::session::trigger::TransitionTables::default();
        let mut references = ReferenceBatch::default();
        for (_, event) in round {
            let relation = event.relation;
            control.check()?;
            // Adjacent FK events can share a scan. Flush before any other
            // trigger can change the referenced keys or raise an error.
            if let Check::Reference(check) = &event.check {
                references.push(event.constraint, check);
                continue;
            }
            references.flush(session, store, tx, path, control, generated)?;
            let Check::Trigger(row) = &event.check else {
                if let Check::Index { row, .. } = &event.check {
                    row.validate(store, tx)?;
                }
                continue;
            };
            // Keep the relation active as long as this round retains its
            // descriptor, including calls to triggers on another table.
            let (table, _) = match targets.entry(relation) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let snapshot = store.engine().catalog_snapshot(tx)?;
                    let resolver = store.catalog()?.resolver(&snapshot).with_search_path(path);
                    entry.insert((
                        resolver.cascade_target(relation)?,
                        session.use_relation(relation),
                    ))
                }
            };
            row.fire(session, tx, generated, table, &transitions)?;
        }
        references.flush(session, store, tx, path, control, generated)?;
        Ok(())
    }
}
