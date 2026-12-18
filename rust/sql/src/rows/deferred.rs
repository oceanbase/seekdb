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
use catalog::{ForeignKey, Oid};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use super::references::DeferredReference;
mod foreign;
use foreign::ReferenceBatch;

#[derive(Default)]
pub(crate) struct DeferredChecks {
    events: Vec<Event>,
    pub(crate) catalog_changed: bool,
    pub(crate) drop_on_commit: Vec<Oid>,
    modes: Modes,
    savepoints: Vec<Savepoint>,
    // Only remember drained events while ROLLBACK TO can make them pending again.
    drained: Vec<usize>,
}

#[derive(Clone, Default)]
struct Modes {
    all: Option<bool>,
    named: BTreeMap<Oid, bool>,
}

struct Savepoint {
    name: Vec<u8>,
    events: usize,
    drops: usize,
    catalog_changed: bool,
    drained: usize,
    modes: Modes,
}

/// The transaction, a nested statement and an exception block can each
/// own pending events. A weak entry lets reentrant DDL consult all of them
/// without borrowing the queues across SQL calls. Dropping an aborted
/// frame releases its references even before it reaches the caller.
#[derive(Default)]
pub(crate) struct PendingRelations(RefCell<BTreeMap<Oid, Weak<Oid>>>);

impl PendingRelations {
    pub(crate) fn contains(&self, oid: Oid) -> bool {
        self.0.borrow().get(&oid).is_some_and(|token| token.strong_count() > 0)
    }

    fn register(&self, oid: Oid, check: &Check) -> Target {
        if matches!(check, Check::Index { conflict: false, .. }) {
            // We recheck at commit to serialize concurrent inserts, but
            // PostgreSQL queues a DDL-blocking event only on a conflict.
            return Target::Recheck(oid);
        }
        let mut targets = self.0.borrow_mut();
        let token = targets.entry(oid).or_default();
        Target::Pending(token.upgrade().unwrap_or_else(|| {
            let active = Arc::new(oid);
            *token = Arc::downgrade(&active);
            active
        }))
    }
}

enum Target {
    Pending(Arc<Oid>),
    Recheck(Oid),
    Drained(Oid),
}

impl Target {
    fn queued(&self) -> Option<Oid> {
        match self {
            Self::Pending(oid) => Some(**oid),
            Self::Recheck(oid) => Some(*oid),
            Self::Drained(_) => None,
        }
    }
}

struct Event {
    target: Target,
    constraint: Oid,
    check: Check,
}

enum Check {
    Trigger(Box<crate::session::trigger::AfterRow>),
    Reference(DeferredReference),
    Index { row: Box<super::IndexRecheck>, conflict: bool },
}

impl DeferredChecks {
    fn record(&mut self, usage: &PendingRelations, relation: Oid, constraint: Oid, check: Check) {
        let target = usage.register(relation, &check);
        self.events.push(Event { target, constraint, check });
    }

    pub(crate) fn record_reference(
        &mut self, usage: &PendingRelations, constraint: Oid, relation: Oid, check: DeferredReference,
    ) {
        self.record(usage, relation, constraint, Check::Reference(check));
    }

    pub(crate) fn record_trigger(
        &mut self, usage: &PendingRelations, relation: Oid, constraint: Oid, row: crate::session::trigger::AfterRow,
    ) {
        self.record(usage, relation, constraint, Check::Trigger(Box::new(row)));
    }

    pub(crate) fn record_index(
        &mut self, usage: &PendingRelations, row: Box<super::IndexRecheck>, conflict: bool,
    ) {
        self.record(usage, row.relation(), row.constraint(), Check::Index { row, conflict });
    }

    pub(crate) fn append(&mut self, mut statement: Self) {
        self.catalog_changed |= statement.catalog_changed;
        self.events.append(&mut statement.events);
        self.drop_on_commit.append(&mut statement.drop_on_commit);
    }

    pub(crate) fn defers(&self, key: &ForeignKey) -> bool {
        self.defers_constraint(key.oid, key.timing)
    }

    pub(crate) fn defers_constraint(&self, oid: Oid, timing: catalog::ConstraintTiming) -> bool {
        use catalog::ConstraintTiming;
        timing != ConstraintTiming::Immediate && self.modes.named.get(&oid).copied()
            .or(self.modes.all).unwrap_or(timing == ConstraintTiming::Deferred)
    }

    pub(crate) fn set_mode(&mut self, selected: Option<&BTreeSet<Oid>>, deferred: bool) {
        if let Some(ids) = selected {
            self.modes.named.extend(ids.iter().map(|&id| (id, deferred)));
        } else {
            self.modes = Modes { all: Some(deferred), named: BTreeMap::new() };
        }
    }

    pub(crate) fn mark_drained(&mut self, selected: Option<&BTreeSet<Oid>>) {
        for (i, event) in self.events.iter_mut().enumerate() {
            let Some(oid) = event.target.queued() else { continue };
            if selected.is_none_or(|ids| ids.contains(&event.constraint)) {
                event.target = Target::Drained(oid);
                self.drained.push(i);
            }
        }
        self.discard_drained();
    }

    fn discard_drained(&mut self) {
        if self.savepoints.is_empty() && !self.drained.is_empty() {
            self.events.retain(|event| event.target.queued().is_some());
            self.drained.clear();
        }
    }

    pub(crate) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push(Savepoint {
            catalog_changed: self.catalog_changed,
            name: name.to_vec(), events: self.events.len(), drops: self.drop_on_commit.len(),
            drained: self.drained.len(), modes: self.modes.clone(),
        });
    }

    pub(crate) fn rollback_to(&mut self, name: &[u8], usage: &PendingRelations) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s.name == name) {
            let point = &self.savepoints[i];
            for slot in self.drained.drain(point.drained..) {
                let event = &mut self.events[slot];
                if let Target::Drained(oid) = event.target {
                    event.target = usage.register(oid, &event.check);
                }
            }
            self.catalog_changed = point.catalog_changed;
            self.events.truncate(point.events);
            self.drop_on_commit.truncate(point.drops);
            self.modes.clone_from(&point.modes);
            self.savepoints.truncate(i + 1);
        }
    }

    pub(crate) fn release(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s.name == name) {
            self.savepoints.truncate(i);
            self.discard_drained();
        }
    }

    /// At commit every remaining constraint must fire, including those
    /// queued by a user function while validating foreign keys.
    pub(crate) fn validate(
        &self, session: &crate::Session, store: &crate::RowStore, tx: &engine::Transaction, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<Oid>> {
        let mut extra = self.validate_selected(session, store, tx, path, None)?;
        let mut drops = self.drop_on_commit.clone();
        drops.append(&mut extra.drop_on_commit);
        // Permit temporary catalog repairs, but never commit a dependency
        // graph that would fail validation at the next server start.
        if self.catalog_changed || extra.catalog_changed {
            let snapshot = store.engine().catalog_snapshot(tx)?;
            if let Err(error) = store.catalog()?.resolver(&snapshot).check_dependencies() {
                if !matches!(error, catalog::Error::InvalidCatalog) { return Err(error.into()); }
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    "cannot commit an inconsistent catalog dependency graph").into());
            }
        }
        Ok(drops)
    }

    /// Named SET CONSTRAINTS changed the selected modes before firing.
    /// New, still-deferred events then belong to the transaction owner.
    /// At commit, process each generation before running the next one.
    pub(crate) fn validate_selected(
        &self, session: &crate::Session, store: &crate::RowStore, tx: &engine::Transaction,
        path: catalog::SearchPath<'_>, selected: Option<&BTreeSet<Oid>>,
    ) -> error::Result<Self> {
        if self.events.is_empty() { return Ok(Self::default()); }
        let probe = session.cancellation_probe();
        let control = session.nested_control(tx, &probe)?;
        let mut generated = self.fire_round(session, store, tx, path, selected, &control)?;
        if selected.is_none() {
            while !generated.events.is_empty() {
                let next = generated.fire_round(session, store, tx, path, None, &control)?;
                generated.events.clear();
                generated.append(next);
            }
        }
        Ok(generated)
    }

    fn fire_round(
        &self, session: &crate::Session, store: &crate::RowStore, tx: &engine::Transaction,
        path: catalog::SearchPath<'_>, selected: Option<&BTreeSet<Oid>>,
        control: &executor::ExecContext<'_>,
    ) -> error::Result<Self> {
        use std::collections::btree_map::Entry;
        let mut generated = Self::default();
        let mut targets = BTreeMap::new();
        let transitions = crate::session::trigger::TransitionTables::default();
        let mut references = ReferenceBatch::default();
        for event in &self.events {
            let Some(relation) = event.target.queued() else { continue };
            if selected.is_some_and(|ids| !ids.contains(&event.constraint)) {
                continue;
            }
            control.check()?;
            // Adjacent FK events can share a scan. Flush before any other
            // trigger can change the referenced keys or raise an error.
            if let Check::Reference(check) = &event.check {
                references.push(event.constraint, check);
                continue;
            }
            references.flush(session, store, tx, path, control, &mut generated)?;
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
                    entry.insert((resolver.cascade_target(relation)?, session.use_relation(relation)))
                }
            };
            row.fire(session, tx, &mut generated, table, &transitions)?;
        }
        references.flush(session, store, tx, path, control, &mut generated)?;
        Ok(generated)
    }
}
