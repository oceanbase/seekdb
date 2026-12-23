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

//! Foreign keys at SET CONSTRAINTS and commit. Adjacent events may share
//! catalog and index reads but must report violations in firing order.
use super::{DeferredChecks, DeferredReference};
use crate::rows::references;
use catalog::{ForeignKey, Oid, Relation};
use std::collections::{btree_map::Entry, BTreeMap};
use values::ScalarValue;

#[derive(Default)]
pub(super) struct ReferenceBatch<'a> {
    events: Vec<(Oid, &'a DeferredReference)>,
    parent_keys: BTreeMap<Oid, ParentKeys<'a>>,
}

// Only keys mentioned in NO ACTION events participate. Rechecking the
// entire FK would also reject unrelated rows under a NOT VALID constraint.
type ParentKeys<'a> = BTreeMap<&'a [u8], Option<Vec<ScalarValue>>>;

struct Probe {
    fk: ForeignKey,
    parent: Relation,
    child: Relation,
    slots: Vec<usize>,
    lookup: row_store::ReferenceLookup<engine::TabletRead>,
    authorized: bool,
}

impl Probe {
    fn open(
        store: &crate::RowStore,
        snapshot: &engine::Snapshot,
        oid: Oid,
    ) -> error::Result<Option<Self>> {
        let catalog = store.catalog()?;
        let Some(fk) = catalog.foreign_key_by_oid(snapshot, oid)? else {
            return Ok(None);
        };
        let child = catalog.key_relation(snapshot, fk.child)?;
        let parent = catalog.key_relation(snapshot, fk.parent)?;
        let slots = fk.slots(&child, false)?;
        let probes = catalog.reference_probes(snapshot, &fk, &parent)?;
        let lookup = row_store::ReferenceLookup::open(probes, |tablet| {
            Ok(store.engine().read(tablet, snapshot, None)?)
        })?;
        Ok(Some(Self {
            fk,
            parent,
            child,
            slots,
            lookup,
            authorized: false,
        }))
    }

    fn find_references(
        &self,
        store: &crate::RowStore,
        snapshot: &engine::Snapshot,
        control: &executor::ExecContext<'_>,
        keys: &mut ParentKeys<'_>,
    ) -> error::Result<()> {
        let target = self.fk.slots(&self.parent, true)?;
        let mut missing = keys.len();
        for leaf in self.child.leaves() {
            let base = store
                .engine()
                .read(leaf.leaf()?.base.tablet, snapshot, None)?;
            let mut rows = row_store::scan(leaf.codec(), &base, None, None)?;
            let physical = leaf.leaf_slots(&self.slots)?;
            while let Some(row) = rows.advance()? {
                control.check()?;
                let mut values = references::project(row.values(), &physical);
                references::coerce_parent_key(&self.parent, &target, &mut values);
                let Some(key) = self.parent.codec().reference_key(&target, &values)? else {
                    continue;
                };
                if let Some(slot) = keys.get_mut(key.as_slice()).filter(|slot| slot.is_none()) {
                    *slot = Some(values);
                    missing -= 1;
                    if missing == 0 {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

impl<'a> ReferenceBatch<'a> {
    pub(super) fn push(&mut self, oid: Oid, check: &'a DeferredReference) {
        if let DeferredReference::Parent { key } = check {
            self.parent_keys.entry(oid).or_default().insert(key, None);
        }
        self.events.push((oid, check));
    }

    pub(super) fn flush(
        &mut self,
        session: &crate::Session,
        store: &crate::RowStore,
        tx: &engine::Transaction,
        path: catalog::SearchPath<'_>,
        control: &executor::ExecContext<'_>,
        generated: &mut DeferredChecks,
    ) -> error::Result<()> {
        if self.events.is_empty() {
            return Ok(());
        }
        let catalog = store.catalog()?;
        let snapshot = store.engine().catalog_snapshot(tx)?;
        let resolver = catalog.resolver(&snapshot).with_search_path(path);
        let mut probes = BTreeMap::new();
        for (oid, check) in self.events.drain(..) {
            control.check()?;
            if let DeferredReference::Child(row) = check {
                if row.superseded(&snapshot)? {
                    continue;
                }
            }
            let probe = match probes.entry(oid) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let probe = Probe::open(store, &snapshot, oid)?;
                    if let (Some(probe), Some(keys)) = (&probe, self.parent_keys.get_mut(&oid)) {
                        probe.find_references(store, &snapshot, control, keys)?;
                    }
                    entry.insert(probe)
                }
            };
            let Some(probe) = probe else { continue };
            let fk = &probe.fk;
            let values = match check {
                DeferredReference::Child(row) => {
                    let values = &row.values;
                    if !probe.authorized {
                        catalog.authorize_reference(&snapshot, fk, None)?;
                        probe.authorized = true;
                    }
                    if !fk.needs_probe(values, &probe.child.schema_name, &probe.child.name)? {
                        continue;
                    }
                    if tx.is_read_only() && !probe.parent.is_temporary() {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::READ_ONLY_SQL_TRANSACTION,
                            "cannot execute SELECT FOR KEY SHARE in a read-only transaction",
                        )
                        .into());
                    }
                    values
                }
                DeferredReference::Parent { key } => {
                    let Some(values) = &self.parent_keys[&oid][key.as_slice()] else {
                        continue;
                    };
                    values
                }
            };
            let compared = references::probe_values(session, tx, fk, values, generated)?;
            if compared.iter().any(ScalarValue::is_null) || !probe.lookup.contains(&compared)? {
                return Err(match check {
                    DeferredReference::Parent { .. } => references::still_referenced(
                        resolver,
                        fk,
                        &probe.parent,
                        &probe.child,
                        values,
                        false,
                    )?,
                    DeferredReference::Child(_) => references::missing_reference(
                        resolver,
                        fk,
                        &probe.child,
                        &probe.parent,
                        &probe.slots,
                        values.clone(),
                    )?,
                });
            }
        }
        self.parent_keys.clear();
        Ok(())
    }
}
