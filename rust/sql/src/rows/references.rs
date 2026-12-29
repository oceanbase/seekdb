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

//! The base statement and referential actions share one rollback boundary.
//! A cascading DML command is a row event. Set-based probes that cannot
//! invoke user triggers can still validate multiple keys in one scan.
use super::{DeferredChecks, Writer};
use crate::session::trigger::RowEvent;
use catalog::{ConstraintTiming, DatabaseCatalog, ForeignKey, ReferenceAction, Relation};
use engine::ObjectLockMode;
use executor::StatementWriter;
use std::collections::BTreeMap;
use std::sync::Arc;
use values::ScalarValue;

#[derive(Default)]
pub(crate) struct References {
    plans: BTreeMap<catalog::Oid, Plans>,
    queued: Vec<RowEvent>,
    // Physical leaf slots must never be applied to subsequent root rows.
    departures: BTreeMap<catalog::Oid, ActionPlan>,
}

#[derive(Default)]
struct Plans {
    indexes: Vec<Arc<super::recheck::Plan>>,
    checks: Vec<Check>,
    actions: Vec<ActionPlan>,
}

struct Check {
    events: catalog::ReferenceEvents,
    key: Arc<ForeignKey>,
    slots: Vec<usize>,
    leaf: Relation,
    rows: Vec<ReferencingRow>,
}

#[derive(Clone, Copy)]
pub(super) struct WrittenRow<'a> {
    pub image: &'a [ScalarValue],
    pub key: &'a [u8],
    pub replaces_own: bool,
}

/// A later write to the same physical key supersedes the check even
/// when it recreates the exact same FK values (SnapshotSelf in PG).
pub(crate) struct ReferencingRow {
    pub(super) values: Vec<ScalarValue>,
    tablet: engine::TabletId,
    key: row_store::RowKey,
    position: engine::WritePosition,
}

impl ReferencingRow {
    pub(super) fn superseded(&self, snapshot: &engine::Snapshot) -> error::Result<bool> {
        Ok(snapshot.changed_since(self.tablet, &self.key, self.position)?)
    }
}

pub(crate) enum DeferredReference {
    Child(ReferencingRow),
    Parent { key: Vec<u8> },
}

pub(crate) struct RowCheck {
    pub(crate) name: Arc<str>,
    key: Arc<ForeignKey>,
    leaf: Relation,
    row: ReferencingRow,
}

impl RowCheck {
    pub(crate) fn batchable(&self) -> bool {
        !self.leaf.has_triggers()
    }

    pub(crate) fn deferred(&self, session: &crate::Session) -> bool {
        session.defers(&self.key)
    }

    pub(crate) fn defer(
        self, writer: &Writer<'_>, locked: &mut std::collections::BTreeSet<catalog::Oid>,
    ) -> error::Result<()> {
        if locked.insert(self.key.parent) {
            writer.session.statement_catalog()?.lock_relation(
                &writer.engine.catalog_transaction(writer.tx), self.key.parent, ObjectLockMode::Share, false,
            )?;
        }
        writer.session.activity.constraints.record_reference(
            self.key.oid, self.leaf.oid(), DeferredReference::Child(self.row),
        );
        Ok(())
    }

    pub(crate) fn validate(
        self, catalog: DatabaseCatalog<'_>, writer: &Writer<'_>, pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        validate_keys(catalog, writer, pending, &self.key, &self.leaf, [self.row])
    }
}

struct ActionPlan {
    events: catalog::ReferenceEvents,
    key: Arc<ForeignKey>,
    slots: Vec<usize>,
    validation: Option<Action>,
}

pub(crate) struct Action {
    pub(crate) batchable: bool,
    pub(crate) name: Arc<str>,
    key: Arc<ForeignKey>,
    changes: BTreeMap<Vec<u8>, (catalog::Oid, Option<Vec<ScalarValue>>)>,
}

pub(super) fn project(row: &[ScalarValue], slots: &[usize]) -> Vec<ScalarValue> {
    slots.iter().map(|&i| row[i].clone()).collect()
}

pub(super) fn coerce_parent_key(parent: &Relation, target: &[usize], compared: &mut [ScalarValue]) {
    for (field, &slot) in compared.iter_mut().zip(target) {
        if let Ok(Some(n)) = field.as_i64() {
            match parent.codec().columns()[slot].column_type.sql_type.base_type().builtin() {
                Some(sql_types::Oid::FLOAT4) => *field = ScalarValue::float(n as f32),
                Some(sql_types::Oid::FLOAT8) => *field = ScalarValue::double(n as f64),
                _ => {}
            }
        }
    }
}

pub(super) fn probe_values<'a>(
    session: &crate::Session, tx: &engine::Transaction, fk: &ForeignKey,
    values: &'a [ScalarValue], pending: &mut DeferredChecks,
) -> error::Result<std::borrow::Cow<'a, [ScalarValue]>> {
    let mut result = std::borrow::Cow::Borrowed(values);
    for &(slot, function) in &fk.casts {
        let converted = match session.reference_function(tx, function, std::slice::from_ref(&values[slot]), pending) {
            Ok(value) => value,
            Err(err) => {
                let mut report = err.downcast::<sql_error::Diagnostic>()?;
                let query = session.reference_query(tx, fk)?;
                report.context = Some(match report.context {
                    Some(context) => format!("{context}\n{query}"),
                    None => query,
                });
                return Err(report.into());
            }
        };
        result.to_mut()[slot] = converted;
    }
    Ok(result)
}

pub(super) fn missing_reference(
    resolver: catalog::Resolver<'_, '_>, fk: &ForeignKey, child: &Relation, parent: &Relation,
    slots: &[usize], values: Vec<ScalarValue>,
) -> error::Result<error::Error> {
    let disclose = resolver.can_read_columns(fk.child, &fk.columns)?;
    Ok(fk.missing_reference(child, parent, slots, values, disclose).into())
}

pub(super) fn still_referenced(
    resolver: catalog::Resolver<'_, '_>,
    fk: &ForeignKey,
    parent: &Relation,
    child: &Relation,
    values: &[ScalarValue],
    restrict: bool,
) -> error::Result<error::Error> {
    let setting = if restrict { "RESTRICT setting of " } else { "" };
    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FOREIGN_KEY_VIOLATION,
        format!(r#"update or delete on table "{}" violates {setting}foreign key constraint "{}" on table "{}""#,
            parent.name, fk.name, child.name));
    let key = if resolver.can_read_columns(fk.parent, &fk.referenced)? {
        let values = fk.slots(parent, true)?.into_iter().zip(values);
        crate::diagnostic::key_description(parent, values)
    } else {
        None
    };
    let still = if restrict { "" } else { "still " };
    report.detail = Some(format!(r#"{} is {still}referenced from table "{}"."#,
        key.as_deref().unwrap_or("Key"), child.name));
    report.constraint = Some(fk.name.clone());
    report.table = Some(child.name.clone());
    report.schema = Some(child.schema_name.to_string());
    Ok(report.into())
}

impl ActionPlan {
    fn schedule(
        &mut self, name: Arc<str>, encoded: Vec<u8>, parent: catalog::Oid,
        next: Option<Vec<ScalarValue>>, ordered: bool, queue: &mut Vec<RowEvent>,
    ) {
        let rule = if next.is_some() { self.key.update } else { self.key.delete };
        let batchable = !ordered && matches!(rule, ReferenceAction::Restrict | ReferenceAction::NoAction);
        let action = || Action { batchable, key: self.key.clone(), name, changes: BTreeMap::new() };
        // A later BEFORE trigger can still defer NO ACTION. Only batch
        // probes that must run immediately regardless of constraint mode.
        if batchable && (rule == ReferenceAction::Restrict || self.key.timing == ConstraintTiming::Immediate) {
            self.validation.get_or_insert_with(action).changes.insert(encoded, (parent, next));
        } else {
            let mut command = action();
            command.changes.insert(encoded, (parent, next));
            queue.push(RowEvent::Reference(Box::new(command)));
        }
    }
}

impl References {
    pub(super) fn needs_prelock(&self) -> bool {
        !self.departures.is_empty() || self.plans.values().any(|plan| {
            !plan.actions.is_empty() || !plan.checks.is_empty() || !plan.indexes.is_empty()
        })
    }

    pub(super) fn order_deletes(
        &self,
        table: &Relation,
        rows: &mut [values::Row],
    ) -> error::Result<()> {
        if rows.len() < 2
            || !table
                .row_triggers(catalog::TriggerEvent::Delete)
                .any(|trigger| trigger.timing() == catalog::TriggerTiming::Before)
        {
            return Ok(());
        }
        let Some(plans) = self.plans.get(&table.oid()) else {
            return Ok(());
        };
        let mut keys = plans
            .checks
            .iter()
            .filter(|check| check.key.child == check.key.parent)
            .peekable();
        if keys.peek().is_none() {
            return Ok(());
        }
        let mut edges = vec![Vec::new(); rows.len()];
        let mut incoming = vec![0usize; rows.len()];
        for check in keys {
            let Some(parent) = plans
                .actions
                .iter()
                .find(|action| action.key.oid == check.key.oid)
            else {
                continue;
            };
            let mut by_key = BTreeMap::new();
            for (i, row) in rows.iter().enumerate() {
                let values = project(row.values(), &parent.slots);
                if let Some(key) = table.codec().reference_key(&parent.slots, &values)? {
                    by_key.insert(key, i);
                }
            }
            for (i, row) in rows.iter().enumerate() {
                let mut values = project(row.values(), &check.slots);
                coerce_parent_key(table, &parent.slots, &mut values);
                if let Some(key) = table.codec().reference_key(&parent.slots, &values)? {
                    if let Some(&target) = by_key.get(&key) {
                        edges[i].push(target);
                        incoming[target] += 1;
                    }
                }
            }
        }
        let mut ready = (0..rows.len())
            .filter(|&i| incoming[i] == 0)
            .collect::<std::collections::BTreeSet<_>>();
        let mut order = Vec::with_capacity(rows.len());
        while let Some(child) = ready.pop_first() {
            order.push(child);
            for &parent in &edges[child] {
                incoming[parent] -= 1;
                if incoming[parent] == 0 {
                    ready.insert(parent);
                }
            }
        }
        if order.len() == rows.len() {
            for i in 0..order.len() {
                let mut next = i;
                while order[next] != i {
                    let target = order[next];
                    rows.swap(next, target);
                    order[next] = next;
                    next = target;
                }
                order[next] = next;
            }
        }
        Ok(())
    }

    pub(crate) fn take_events(&mut self) -> impl Iterator<Item = RowEvent> + '_ {
        self.queued.drain(..)
    }

    /// A same-key UPDATE of our own insert invalidates the original
    /// queued event. The new row needs its own place in trigger order.
    pub(super) fn replaces_own(
        &self, snapshot: &engine::Snapshot, leaf: &Relation, old: &[ScalarValue],
    ) -> error::Result<bool> {
        if !self.plans.get(&leaf.oid()).is_some_and(|plan| !plan.checks.is_empty()) {
            return Ok(false);
        }
        let key = row_store::row_key(leaf.codec(), old)?;
        Ok(snapshot.written_by_owner(leaf.leaf()?.base.tablet, &key)?)
    }

    pub(super) fn record(
        &mut self,
        resolver: catalog::Resolver<'_, '_>,
        snapshot: &engine::Snapshot,
        target: &Relation,
        leaf: &Relation,
        moved: bool,
        old: Option<&[ScalarValue]>,
        new: Option<WrittenRow<'_>>,
    ) -> error::Result<()> {
        if let Some(WrittenRow { image: row, key: physical_key, replaces_own }) = new {
            // A cross-partition UPDATE checks the INSERT on the destination
            // even when its key is unchanged or the UPDATE trigger is off.
            let prior = old.filter(|_| !moved);
            let mut position = None;
            let mut write_position = || -> error::Result<engine::WritePosition> {
                Ok(match position {
                    Some(position) => position,
                    None => *position.insert(snapshot.current_write_position()?),
                })
            };
            if let Some(plan) = self.plans.get(&leaf.oid()).filter(|p| !p.indexes.is_empty()) {
                let position = write_position()?;
                for index in &plan.indexes {
                    if let Some(row) = index.capture(leaf, row, physical_key, position)? {
                        self.queued.push(RowEvent::Recheck(Box::new(row)));
                    }
                }
            }
            for check in self.plans.get_mut(&leaf.oid()).into_iter().flat_map(|p| &mut p.checks) {
                let name = if prior.is_some() { &check.events.check_update } else { &check.events.check_insert };
                let Some(name) = name else { continue };
                if prior.is_some() {
                    for &(_, function) in &check.key.casts {
                        resolver.require_execute(function)?;
                    }
                }
                if !replaces_own && prior.is_some_and(|old| check.slots.iter().all(|&i| old[i] == row[i])) {
                    continue;
                }
                let values = project(row, &check.slots);
                let nulls = values.iter().filter(|v| v.is_null()).count();
                if nulls > 0 && (!check.key.match_full || nulls == values.len()) {
                    continue;
                }
                let row = ReferencingRow {
                    values, tablet: leaf.leaf()?.base.tablet, key: row_store::RowKey::from_slice(physical_key),
                    position: write_position()?,
                };
                if leaf.has_triggers() || check.key.timing != ConstraintTiming::Immediate {
                    self.queued.push(RowEvent::Check(Box::new(RowCheck {
                        name: name.clone(), key: check.key.clone(), leaf: leaf.clone(), row,
                    })));
                } else {
                    check.rows.push(row);
                }
            }
        }
        if let Some(old) = old {
            // Referenced-side actions on a move are UPDATE events at the
            // named target. A leaf-local DELETE is queued on departure.
            let id = if moved { target.oid() } else { leaf.oid() };
            for action in self.plans.get_mut(&id).into_iter().flat_map(|p| &mut p.actions) {
                let name = if new.is_some() { &action.events.on_update } else { &action.events.on_delete };
                let Some(name) = name.clone() else { continue };
                let previous = project(old, &action.slots);
                // The target owns both the row image and the bound slots.
                // A partition can omit its parent's hidden locator column.
                let Some(key) = target.codec().reference_key(&action.slots, &previous)? else {
                    continue;
                };
                let next = new.map(|row| project(row.image, &action.slots));
                if let Some(values) = &next {
                    // Cascades propagate the stored representation, including
                    // transitions between IEEE negative and positive zero.
                    if previous.iter().zip(values).all(|(before, after)| {
                        match (before.as_float(), after.as_float()) {
                            (Ok(Some(a)), Ok(Some(b))) => a.to_bits() == b.to_bits(),
                            _ => before == after,
                        }
                    }) {
                        continue;
                    }
                }
                // The event belongs to the parent even when no child currently
                // references this key. Its final-state probe runs at commit.
                let parent = if moved { action.key.parent } else { leaf.oid() };
                action.schedule(name, key, parent, next, leaf.has_triggers(), &mut self.queued);
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    /// A partition move is an UPDATE at the query target but a DELETE
    /// for a foreign key that names only the source leaf.
    pub(super) fn record_departure(
        &mut self, root: &Relation, source: &Relation, before: &[ScalarValue],
    ) -> error::Result<()> {
        let catalog = self.session.statement_catalog()?;
        let snapshot = self.engine.catalog_snapshot(self.tx)?;
        for id in self.resolver.ancestors(source.oid())?.into_iter().take_while(|&id| id != root.oid()) {
            for (key, events) in catalog.foreign_key_events(&snapshot, id, self.session.is_replica())?
                .into_iter().filter(|(k, _)| k.parent == id) {
                let Some(name) = events.on_delete.clone() else { continue };
                if id != source.oid() {
                    let ancestor = catalog.key_relation(&snapshot, id)?;
                    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        "cannot move tuple across partitions when a non-root ancestor of the source partition is directly referenced in a foreign key");
                    report.detail = Some(format!(r#"A foreign key points to ancestor "{}" but not the root ancestor "{}"."#, ancestor.name, root.name));
                    report.hint = Some(format!(r#"Consider defining the foreign key on table "{}"."#, root.name));
                    return Err(report.into());
                }
                let slots = key.slots(source, true)?;
                let values = project(before, &slots);
                let Some(encoded) = source.codec().reference_key(&slots, &values)? else { continue };
                catalog.lock_relation(&self.engine.catalog_transaction(self.tx), key.child, ObjectLockMode::RowExclusive, false)?;
                let action = self.references.departures.entry(key.oid).or_insert_with(|| ActionPlan {
                    events, key: Arc::new(key), slots, validation: None,
                });
                action.schedule(name, encoded, id, None, source.has_triggers(), &mut self.references.queued);
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_references(
        &mut self,
        catalog: DatabaseCatalog<'_>,
        relation: &Relation,
    ) -> error::Result<()> {
        let tx = self.tx;
        let snapshot = self.engine.catalog_snapshot(tx)?;
        let mut refs = References::default();
        let oid = relation.oid();
        // Bind slots in the named target's row order but select the
        // trigger by the physical row's relation. A leaf may also have
        // its own independent constraint.
        let slots = |key: &ForeignKey, referenced| -> error::Result<Vec<usize>> {
            let owner = if referenced { key.parent } else { key.child };
            if owner == oid {
                return Ok(key.slots(relation, referenced)?);
            }
            let root = catalog.key_relation(&snapshot, owner)?;
            key.slots(&root, referenced)?.into_iter().map(|slot| {
                let name = &root.codec().columns()[slot].name;
                relation.codec().columns().iter().position(|c| c.name == *name)
                    .ok_or_else(|| catalog::Error::InvalidCatalog.into())
            }).collect()
        };
        let leaves = relation.leaves().iter().filter(|_| relation.is_partitioned());
        for target in std::iter::once(relation).chain(leaves) {
            let id = target.oid();
            if !target.is_partitioned() {
                let indexes = super::recheck::Plan::bind(self, target)?;
                if !indexes.is_empty() { refs.plans.entry(id).or_default().indexes = indexes; }
            }
            for (key, events) in catalog.foreign_key_events(&snapshot, id, self.session.is_replica())? {
                if !target.is_partitioned() && (events.check_insert.is_some() || events.check_update.is_some()) {
                    refs.plans.entry(id).or_default().checks.push(Check {
                        events: events.clone(),
                        slots: slots(&key, false)?,
                        key: Arc::new(key.clone()),
                        leaf: target.clone(),
                        rows: Vec::new(),
                    });
                }
                if events.on_update.is_some() || events.on_delete.is_some() {
                    catalog.lock_relation(&self.engine.catalog_transaction(tx), key.child, ObjectLockMode::RowExclusive, false)?;
                    refs.plans.entry(id).or_default().actions.push(ActionPlan {
                        events,
                        slots: slots(&key, true)?,
                        key: Arc::new(key),
                        validation: None,
                    });
                }
            }
        }
        self.references = refs;
        Ok(())
    }

    pub(crate) fn take_references(&mut self) -> References {
        let mut all = std::mem::take(&mut self.references);
        for action in std::mem::take(&mut all.departures).into_values() {
            all.plans.entry(action.key.parent).or_default().actions.push(action);
        }
        all
    }
}

impl References {
    pub(crate) fn append(&mut self, other: Self) {
        for (id, other) in other.plans {
            let plans = self.plans.entry(id).or_default();
            plans.checks.extend(other.checks);
            plans.actions.extend(other.actions);
        }
    }

    // Deferrable keys that are immediate at end of query can rejoin
    // their original probe batch when no user trigger observes row order.
    // The same constraint can occur in several writers in a single query.
    pub(crate) fn batch_check(&mut self, check: RowCheck) -> error::Result<()> {
        let plan = self.plans.get_mut(&check.leaf.oid())
            .and_then(|p| p.checks.iter_mut().find(|c| Arc::ptr_eq(&c.key, &check.key)))
            .ok_or_else(sql_error::invalid_row)?;
        plan.rows.push(check.row);
        Ok(())
    }

    pub(crate) fn batch_action(&mut self, action: Action) -> error::Result<()> {
        let plan = self.plans.get_mut(&action.key.parent)
            .and_then(|p| p.actions.iter_mut().find(|a| Arc::ptr_eq(&a.key, &action.key)))
            .ok_or_else(sql_error::invalid_row)?;
        if let Some(batch) = &mut plan.validation {
            batch.changes.extend(action.changes);
        } else {
            plan.validation = Some(action);
        }
        Ok(())
    }

    pub(crate) fn validate(
        mut self,
        catalog: DatabaseCatalog<'_>,
        writer: &Writer<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        debug_assert!(self.queued.is_empty());
        for action in self.plans.values_mut().flat_map(|p| &mut p.actions).filter_map(|plan| plan.validation.take()) {
            let snapshot = writer.engine.catalog_snapshot(writer.tx)?;
            let child = catalog.key_relation(&snapshot, action.child())?;
            action.apply(writer, &mut writer.nested().direct(), catalog, &snapshot, &child)?;
        }
        for check in self.plans.into_values().flat_map(|p| p.checks) {
            if check.rows.is_empty() {
                continue;
            }
            validate_keys(catalog, writer, pending, &check.key, &check.leaf, check.rows)?;
        }
        Ok(())
    }
}

fn validate_keys(
    catalog: DatabaseCatalog<'_>, writer: &Writer<'_>, pending: &mut DeferredChecks,
    fk: &ForeignKey, leaf: &Relation, rows: impl IntoIterator<Item = ReferencingRow>,
) -> error::Result<()> {
    // RowShare protects the parent definition. KeyShare protects only
    // the referenced tuple against deletion or a key change. A blocker
    // or intervening commit uses the statement's normal retry path.
    catalog.lock_relation(&writer.engine.catalog_transaction(writer.tx),
        fk.parent, ObjectLockMode::RowShare, false)?;
    let snapshot = writer.engine.catalog_snapshot(writer.tx)?;
    catalog.authorize_reference(&snapshot, fk, None)?;
    let parent = catalog.key_relation(&snapshot, fk.parent)?;
    let operators = catalog.reference_equalities(&snapshot, fk)?;
    let probes = catalog.reference_probes(&snapshot, fk, &parent)?.into_iter()
        .map(|(base, probe)| Ok((base, writer.engine.read(probe.tablet, &snapshot, None)?, probe)))
        .collect::<error::Result<Vec<_>>>()?;
    'reference: for row in rows {
        // Sibling cascades may replace this tuple more than once before
        // the first check fires, even on a table with no user triggers.
        if row.superseded(&snapshot)?
            || !fk.needs_probe(&row.values, &leaf.schema_name, &leaf.name)?
        {
            continue;
        }
        let values = row.values;
        let compared = probe_values(writer.session, writer.tx, fk, &values, pending)?;
        'candidate: for (base, read, probe) in &probes {
            if compared.iter().any(ScalarValue::is_null) { break; }
            let key = probe.key(&compared)?;
            let Some(row) = read.get_many(&[&key])?.pop().flatten() else { continue };
            let locator = probe.locator(base.tablet, &key, &row.value)?;
            for &(slot, function) in &operators {
                let v = compared[slot].clone();
                let equal = writer.session.reference_function(writer.tx, function, &[v.clone(), v], pending)?;
                if equal.as_i64().map_err(physical_expr::Error::from)? != Some(1) { continue 'candidate; }
            }
            if !operators.is_empty() {
                // A volatile equality function may update the row.
                // Do not lock a replacement version as the original.
                let latest = writer.engine.catalog_snapshot(writer.tx)?;
                if writer.engine.read(base.tablet, &latest, None)?.get_many(&[locator])?.pop().flatten().is_none() {
                    continue;
                }
            }
            writer.engine.lock_row(writer.tx, writer.statement, *base, locator,
                engine::RowLockMode::KeyShare, true)?;
            continue 'reference;
        }
        let key = catalog.leaf_check(&snapshot, fk, leaf.oid())?;
        let child = catalog.key_relation(&snapshot, leaf.oid())?;
        let slots = key.slots(&child, false)?;
        return Err(missing_reference(writer.resolver, &key, &child, &parent, &slots, values)?);
    }
    Ok(())
}

impl Action {
    pub(crate) fn deferred(&self, session: &crate::Session) -> bool {
        let update = self.changes.first_key_value().is_some_and(|(_, (_, next))| next.is_some());
        let rule = if update { self.key.update } else { self.key.delete };
        rule == ReferenceAction::NoAction && session.defers(&self.key)
    }

    pub(crate) fn defer(self, constraints: &super::ConstraintEvents) {
        for (key, (relation, _)) in self.changes {
            constraints.record_reference(self.key.oid, relation, DeferredReference::Parent { key });
        }
    }

    pub(crate) fn child(&self) -> catalog::Oid {
        self.key.child
    }

    pub(crate) fn assigned_columns(&self) -> Vec<u64> {
        if self.event() != Some(catalog::TriggerEvent::Update) { return Vec::new(); }
        if self.changes.first_key_value().is_some_and(|(_, (_, values))| values.is_none()) {
            if let Some(columns) = &self.key.delete_columns { return columns.to_vec(); }
        }
        self.key.columns.to_vec()
    }

    /// Each writer processes one SQL event. SET NULL and SET DEFAULT
    /// always issue an UPDATE, including when initiated by a DELETE.
    pub(crate) fn event(&self) -> Option<catalog::TriggerEvent> {
        let update = self.changes.first_key_value()?.1.1.is_some();
        match if update { self.key.update } else { self.key.delete } {
            ReferenceAction::NoAction | ReferenceAction::Restrict => None,
            ReferenceAction::Cascade if !update => Some(catalog::TriggerEvent::Delete),
            _ => Some(catalog::TriggerEvent::Update),
        }
    }

    pub(crate) fn apply(
        &self,
        writer: &Writer<'_>,
        output: &mut impl StatementWriter<Storage = Relation, Error = error::Error>,
        catalog: DatabaseCatalog<'_>,
        snapshot: &engine::Snapshot,
        child: &Relation,
    ) -> error::Result<()> {
        let fk = &self.key;
        let mut replacement = None;
        let mut still_present = |values: &[ScalarValue]| -> error::Result<bool> {
            if replacement.is_none() {
                let parent = catalog.key_relation(snapshot, fk.parent)?;
                let probes = catalog.reference_probes(snapshot, fk, &parent)?;
                replacement = Some(row_store::ReferenceLookup::open(probes,
                    |tablet| Ok(writer.engine.read(tablet, snapshot, None)?))?);
            }
            Ok(replacement.as_ref().ok_or(catalog::Error::InvalidCatalog)?.contains(values)?)
        };
        let slots = fk.slots(child, false)?;
        let parent = catalog.key_relation(snapshot, fk.parent)?;
        let target = fk.slots(&parent, true)?;
        for leaf in child.leaves() {
            let base = writer
                .engine
                .read(leaf.leaf()?.base.tablet, snapshot, None)?;
            let mut rows = row_store::scan(leaf.codec(), &base, None, None)?;
            while let Some(row) = rows.advance()? {
                let projected = leaf.parent_values(row.values())?;
                let old = projected.as_ref();
                let mut compared = project(old, &slots);
                coerce_parent_key(&parent, &target, &mut compared);
                let Some(key) = parent.codec().reference_key(&target, &compared)? else {
                    continue;
                };
                let Some((source, next)) = self.changes.get(&key) else {
                    continue;
                };
                let rule = if next.is_some() { fk.update } else { fk.delete };
                if matches!(rule, ReferenceAction::Restrict | ReferenceAction::NoAction) {
                    let values = project(old, &slots);
                    if rule == ReferenceAction::NoAction && still_present(&values)? { continue; }
                    let action = catalog.foreign_branch(snapshot, fk, *source, true)?;
                    let parent = catalog.key_relation(snapshot, action.parent)?;
                    return Err(still_referenced(writer.resolver, &action, &parent, child, &compared,
                        rule == ReferenceAction::Restrict)?);
                }
                if rule == ReferenceAction::Cascade && next.is_none() {
                    output.delete(child, old)?;
                    continue;
                }
                let mut after = old.to_vec();
                let updated = if next.is_none() { fk.delete_columns.as_ref().unwrap_or(&fk.columns) } else { &fk.columns };
                for (i, &slot) in slots.iter().enumerate() {
                    if !updated.contains(&fk.columns[i]) { continue; }
                    after[slot] = match rule {
                        ReferenceAction::Cascade => {
                            let value = &next.as_ref().ok_or(catalog::Error::InvalidCatalog)?[i];
                            let column = &child.codec().columns()[slot];
                            let ty = column.column_type.sql_type.builtin();
                            match (value.as_decimal(), ty) {
                                (_, Some(ty @ (sql_types::Oid::INT2 | sql_types::Oid::INT4 | sql_types::Oid::INT8)))
                                    if matches!(value.as_float(), Ok(Some(_))) => {
                                        let n = value.as_float().map_err(physical_expr::Error::from)?.ok_or(catalog::Error::InvalidCatalog)?;
                                        physical_expr::postgres_input(n.round_ties_even().to_string(), ty, -1)?
                                    }
                                (Ok(Some(n)), Some(ty @ (sql_types::postgres::Oid::INT2 |
                                    sql_types::postgres::Oid::INT4 | sql_types::postgres::Oid::INT8))) =>
                                    physical_expr::postgres_input(n.round_to_i128_saturating().to_string(), ty, -1)?,
                                _ => value.clone(),
                            }
                        }
                        ReferenceAction::SetNull => ScalarValue::NULL,
                        ReferenceAction::SetDefault => match child.default_expression(slot) {
                            Some(expr) => crate::compile_row_expression(&expr, &[])?.evaluate(&[])?,
                            None => child
                                .codec()
                                .default_value(slot)
                                .cloned()
                                .unwrap_or(ScalarValue::NULL),
                        },
                        _ => return Err(catalog::Error::InvalidCatalog.into()),
                    };
                }
                // Reassigning the old key bypasses the unchanged-key check
                // on the child. SET DEFAULT must still find a surviving parent.
                if rule == ReferenceAction::SetDefault && slots.iter().all(|&i| after[i] == old[i]) {
                    let values = project(old, &slots);
                    if !still_present(&values)? {
                        let parent = catalog.key_relation(snapshot, fk.parent)?;
                        return Err(still_referenced(writer.resolver, fk, &parent, child, &values, false)?);
                    }
                }
                output.update(child, old, &after, updated)?;
            }
        }
        Ok(())
    }
}
