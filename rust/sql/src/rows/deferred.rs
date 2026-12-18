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

//! Deferred index constraints check the final contents of a changed leaf.
//! Deferred foreign keys are checked against the final state of the affected
//! keys. A full validation here would also reject pre-existing NOT VALID rows.
use catalog::{ForeignKey, Oid};
use std::collections::{BTreeMap, BTreeSet};
use values::ScalarValue;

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

struct Event {
    pending: bool,
    relation: Oid,
    constraint: Oid,
    check: Check,
}

enum Check {
    Trigger(Box<crate::session::trigger::AfterRow>),
    Reference { key: Vec<u8>, parent_change: bool },
    Index {
        index: Oid,
        timing: catalog::ConstraintTiming,
        details: crate::diagnostic::RowDetails,
        style: sql_types::postgres::DateStyle,
    },
}

fn identity(values: &[ScalarValue]) -> error::Result<Vec<u8>> {
    // A partially null MATCH FULL key must also survive until the check.
    let mut bytes = Vec::new();
    for value in values {
        match row_store::equality_key(std::slice::from_ref(value))? {
            None => bytes.push(0),
            Some(key) => {
                bytes.push(1);
                bytes.extend_from_slice(&key.len().to_be_bytes());
                bytes.extend(key);
            }
        }
    }
    Ok(bytes)
}

impl ddl::PendingTriggers for DeferredChecks {
    fn has_pending(&self, relation: Oid) -> bool {
        self.events.iter().any(|event| event.pending && event.relation == relation)
    }
}

impl DeferredChecks {
    pub(super) fn record(
        &mut self,
        fk: &ForeignKey,
        relation: Oid,
        values: &[ScalarValue],
        parent_change: bool,
    ) -> error::Result<()> {
        self.events.push(Event {
            pending: true,
            relation,
            constraint: fk.oid,
            check: Check::Reference { key: identity(values)?, parent_change },
        });
        Ok(())
    }

    pub(crate) fn record_trigger(&mut self, relation: Oid, constraint: Oid, row: crate::session::trigger::AfterRow) {
        self.events.push(Event { pending: true, relation, constraint, check: Check::Trigger(Box::new(row)) });
    }

    pub(super) fn record_indexes(
        &mut self, resolver: catalog::Resolver<'_, '_>, table: &catalog::Relation,
        details: &crate::diagnostic::RowDetails, style: sql_types::postgres::DateStyle,
    ) -> error::Result<()> {
        for key in table.indexes() {
            if key.timing == catalog::ConstraintTiming::Immediate
                || self.events.iter().any(|e| matches!(e.check, Check::Index { index, .. } if index == key.oid))
            {
                continue;
            }
            self.events.push(Event {
                pending: true, relation: table.oid(),
                constraint: resolver.index_constraint_owner(table.oid(), key.oid)?,
                check: Check::Index { index: key.oid, timing: key.timing, details: details.clone(), style },
            });
        }
        Ok(())
    }

    pub(crate) fn finish_indexes(
        &mut self, session: &crate::Session, store: &crate::RowStore, tx: &engine::Transaction,
    ) -> error::Result<()> {
        for event in &mut self.events {
            let Check::Index { timing, .. } = event.check else { continue };
            if event.pending && !session.defers_constraint(event.constraint, timing)
            {
                event.validate_index(store, tx)?;
                event.pending = false;
            }
        }
        self.events.retain(|event| event.pending);
        Ok(())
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
            if event.pending && selected.is_none_or(|ids| ids.contains(&event.constraint)) {
                event.pending = false;
                self.drained.push(i);
            }
        }
        self.discard_drained();
    }

    fn discard_drained(&mut self) {
        if self.savepoints.is_empty() && !self.drained.is_empty() {
            self.events.retain(|event| event.pending);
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

    pub(crate) fn rollback_to(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|s| s.name == name) {
            let point = &self.savepoints[i];
            for slot in self.drained.drain(point.drained..) {
                self.events[slot].pending = true;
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
        let mut catalog_changed = self.catalog_changed;
        loop {
            drops.append(&mut extra.drop_on_commit);
            catalog_changed |= extra.catalog_changed;
            if extra.events.is_empty() { break; }
            extra = extra.validate_selected(session, store, tx, path, None)?;
        }
        // Permit temporary catalog repairs, but never commit a dependency
        // graph that would fail validation at the next server start.
        if catalog_changed {
            let snapshot = store.engine().catalog_snapshot(tx)?;
            if let Err(error) = store.catalog()?.resolver(&snapshot).check_dependencies() {
                if !matches!(error, catalog::Error::InvalidCatalog) { return Err(error.into()); }
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    "cannot commit an inconsistent catalog dependency graph").into());
            }
        }
        Ok(drops)
    }

    /// Use one current relation descriptor per target for each round. The
    /// next round may see DDL performed by an earlier trigger function.
    fn fire_triggers(
        events: &[Event], session: &crate::Session, store: &crate::RowStore,
        tx: &engine::Transaction, path: catalog::SearchPath<'_>, selected: Option<&BTreeSet<Oid>>,
    ) -> error::Result<Self> {
        use std::collections::btree_map::Entry;
        let mut generated = Self::default();
        let mut targets = BTreeMap::new();
        let transitions = crate::session::trigger::TransitionTables::default();
        for event in events {
            let Check::Trigger(row) = &event.check else { continue };
            if !event.pending || selected.is_some_and(|ids| !ids.contains(&event.constraint)) {
                continue;
            }
            let table = match targets.entry(event.relation) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let snapshot = store.engine().catalog_snapshot(tx)?;
                    let resolver = store.catalog()?.resolver(&snapshot).with_search_path(path);
                    entry.insert(resolver.cascade_target(event.relation)?)
                }
            };
            row.fire(session, tx, &mut generated, table, &transitions)?;
        }
        Ok(generated)
    }

    /// A named SET CONSTRAINTS switches only the selected constraints.
    /// Return the effects of this round to the transaction owner so it can
    /// append still-deferred events after marking the original set drained.
    pub(crate) fn validate_selected(
        &self, session: &crate::Session, store: &crate::RowStore, tx: &engine::Transaction,
        path: catalog::SearchPath<'_>, selected: Option<&BTreeSet<Oid>>,
    ) -> error::Result<Self> {
        let mut generated = Self::default();
        if self.events.is_empty() {
            return Ok(generated);
        }
        let control = session.nested_control(tx, std::time::Instant::now())?;
        // A deferred trigger can itself enqueue constraints. Process each
        // generation before opening the final-state index and FK snapshots.
        let mut nested = Self::fire_triggers(&self.events, session, store, tx, path, selected)?;
        if selected.is_some() {
            // The selected modes were already changed before firing. New
            // writes have checked immediate constraints in their own layer.
            generated.append(std::mem::take(&mut nested));
        }
        let current = &mut nested;
        let mut offset = 0;
        while offset < current.events.len() {
            control.check()?;
            let end = current.events.len();
            let extra = Self::fire_triggers(&current.events[offset..end], session, store, tx, path, None)?;
            current.append(extra);
            offset = end;
        }
        generated.catalog_changed |= nested.catalog_changed;
        generated.drop_on_commit.append(&mut nested.drop_on_commit);
        let engine = store.engine();
        let catalog = store.catalog()?;
        let snapshot = engine.catalog_snapshot(tx)?;
        let resolver = catalog.resolver(&snapshot).with_search_path(path);
        let mut checked = BTreeSet::new();
        let mut affected = BTreeMap::<Oid, BTreeMap<&[u8], bool>>::new();
        for event in self.events.iter().filter(|event| selected.is_none_or(|ids| ids.contains(&event.constraint)))
            .chain(&nested.events) {
            if !event.pending || matches!(event.check, Check::Trigger(_)) {
                continue;
            }
            let Check::Reference { key, parent_change } = &event.check else {
                if checked.insert((event.relation, event.constraint)) {
                    event.validate_index(store, tx)?;
                }
                continue;
            };
            affected
                .entry(event.constraint)
                .or_default()
                .entry(key)
                .or_insert(*parent_change);
        }
        for (oid, keys) in affected {
            let Some(fk) = catalog.foreign_key_by_oid(&snapshot, oid)? else {
                continue;
            };
            let child = catalog.key_relation(&snapshot, fk.child)?;
            let parent = catalog.key_relation(&snapshot, fk.parent)?;
            let slots = fk.slots(&child, false)?;
            if keys.values().any(|parent_change| !parent_change) {
                catalog.authorize_reference(&snapshot, &fk, None)?;
            }
            let probes = catalog.reference_probes(&snapshot, &fk, &parent)?;
            let lookup = row_store::ReferenceLookup::open(probes,
                |tablet| Ok(engine.read(tablet, &snapshot, None)?))?;
            for leaf in child.leaves() {
                let base = engine.read(leaf.leaf()?.base.tablet, &snapshot, None)?;
                let mut rows = row_store::scan(leaf.codec(), &base, None, None)?;
                let physical = leaf.leaf_slots(&slots)?;
                while let Some(row) = rows.advance()? {
                    let values = super::references::project(row.values(), &physical);
                    let Some(&parent_change) = keys.get(identity(&values)?.as_slice()) else {
                        continue;
                    };
                    if !fk.needs_probe(&values, &child.schema_name, &child.name)? { continue; }
                    if !parent_change && tx.is_read_only() && !parent.is_temporary() {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::READ_ONLY_SQL_TRANSACTION,
                            "cannot execute SELECT FOR KEY SHARE in a read-only transaction").into());
                    }
                    let compared = super::references::probe_values(session, tx, &fk, &values, &mut generated)?;
                    if compared.iter().any(ScalarValue::is_null) || !lookup.contains(&compared)? {
                        if parent_change {
                            return Err(super::references::still_referenced(
                                resolver, &fk, &parent, &child, &values, false,
                            )?);
                        }
                        return Err(super::references::missing_reference(resolver, &fk, &child, &parent, &slots, values)?);
                    }
                }
            }
        }
        Ok(generated)
    }
}

impl Event {
    fn validate_index(&self, store: &crate::RowStore, tx: &engine::Transaction) -> error::Result<()> {
        let Check::Index { index, details, style, .. } = &self.check else { unreachable!() };
        let engine = store.engine();
        let catalog = store.catalog()?;
        // Serialize final checks, then acquire a fresh snapshot. Two concurrent
        // transactions must not both validate against an absent committed key.
        catalog.lock_relation(&engine.catalog_transaction(tx), *index, engine::ObjectLockMode::Exclusive, false)?;
        let snapshot = engine.catalog_snapshot(tx)?;
        let table = catalog.key_relation(&snapshot, self.relation)?;
        let target = table.index_target(*index)?;
        let base = engine.read(table.leaf()?.base.tablet, &snapshot, None)?;
        let mut rows = row_store::scan(table.codec(), &base, None, None)?;
        let mut seen = BTreeSet::new();
        while let Some(row) = rows.advance()? {
            if target.constraint_key(table.codec(), row.values())?
                .is_some_and(|key| !seen.insert(key))
            {
                let error = row_store::Error::DuplicateKey { tablet: target.tablet };
                return Err(crate::diagnostic::write_failure(details, *style, error, &table, row.values()));
            }
        }
        Ok(())
    }
}
