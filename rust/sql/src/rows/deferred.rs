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

//! Deferred foreign keys are checked against the final state of the affected
//! keys. A full validation here would also reject pre-existing NOT VALID rows.
use catalog::{ForeignKey, Oid};
use std::collections::BTreeMap;
use values::ScalarValue;

#[derive(Default)]
pub(crate) struct DeferredChecks {
    events: Vec<Event>,
    triggers: Vec<AfterTrigger>,
    fired: usize,
    pub(crate) immediate: bool,
    savepoints: Vec<Checkpoint>,
}

struct Checkpoint {
    name: Vec<u8>,
    checks: usize,
    triggers: usize,
    fired: usize,
    immediate: bool,
}

pub(crate) struct AfterTrigger {
    pub table: catalog::Relation,
    pub trigger: String,
    pub role: Oid,
    pub new: Vec<ScalarValue>,
}

struct Event {
    relation: Oid,
    constraint: Oid,
    key: Vec<u8>,
    parent_change: bool,
}

fn identity(values: &[ScalarValue], formats: &[row_store::KeyFormat]) -> error::Result<Vec<u8>> {
    // A partially null MATCH FULL key must also survive until the check.
    let mut bytes = Vec::new();
    for (value, format) in values.iter().zip(formats) {
        match row_store::equality_key(std::slice::from_ref(value), std::slice::from_ref(format))? {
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
        self.events.iter().any(|event| event.relation == relation)
            || self.pending_triggers().iter().any(|action| action.table.oid() == relation)
    }
}

impl DeferredChecks {
    pub(super) fn record(
        &mut self,
        fk: &ForeignKey,
        values: &[ScalarValue],
        formats: &[row_store::KeyFormat],
        parent_change: bool,
    ) -> error::Result<()> {
        self.events.push(Event {
            relation: if parent_change { fk.parent } else { fk.child },
            constraint: fk.oid,
            key: identity(values, formats)?,
            parent_change,
        });
        Ok(())
    }

    pub(crate) fn append(&mut self, mut statement: Self) {
        self.events.append(&mut statement.events);
        self.triggers.extend(statement.triggers.into_iter().skip(statement.fired));
    }

    pub(crate) fn queue(&mut self, action: AfterTrigger) {
        self.triggers.push(action);
    }

    pub(crate) fn pending_triggers(&self) -> &[AfterTrigger] {
        &self.triggers[self.fired..]
    }

    pub(crate) fn mark_immediate(&mut self) {
        self.fired = self.triggers.len();
        self.immediate = true;
    }

    pub(crate) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push(Checkpoint {
            name: name.into(), checks: self.events.len(), triggers: self.triggers.len(),
            fired: self.fired, immediate: self.immediate,
        });
    }

    pub(crate) fn rollback_to(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|point| point.name == name) {
            let point = &self.savepoints[i];
            self.events.truncate(point.checks);
            self.triggers.truncate(point.triggers);
            self.fired = point.fired;
            self.immediate = point.immediate;
            self.savepoints.truncate(i + 1);
        }
    }

    pub(crate) fn release(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|point| point.name == name) {
            self.savepoints.truncate(i);
        }
    }

    pub(crate) fn validate(
        &self,
        store: &crate::RowStore,
        tx: &engine::Transaction,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<()> {
        if self.events.is_empty() {
            return Ok(());
        }
        let engine = store.engine();
        let catalog = store.catalog()?;
        let snapshot = engine.catalog_snapshot(tx)?;
        let resolver = catalog.resolver(&snapshot).with_search_path(path);
        let mut affected = BTreeMap::<Oid, BTreeMap<&[u8], bool>>::new();
        for event in &self.events {
            affected
                .entry(event.constraint)
                .or_default()
                .entry(&event.key)
                .or_insert(event.parent_change);
        }
        for (oid, keys) in affected {
            let Some(fk) = catalog.foreign_key_by_oid(&snapshot, oid)? else {
                continue;
            };
            let child = catalog.key_relation(&snapshot, fk.child)?;
            let parent = catalog.key_relation(&snapshot, fk.parent)?;
            let slots = fk.slots(&child, false)?;
            let formats = super::references::key_formats(&child, &slots);
            let contains = catalog.reference_lookup(&snapshot, &fk, &parent,
                |tablet| Ok(engine.read(tablet, &snapshot, None)?))?;
            for leaf in child.leaves() {
                let base = engine.read(leaf.leaf()?.base.tablet, &snapshot, None)?;
                let mut rows = row_store::scan(leaf.codec(), &base, None, None)?;
                let physical = leaf.leaf_slots(&slots)?;
                while let Some(row) = rows.advance()? {
                    let values = super::references::project(row.values(), &physical);
                    let Some(&parent_change) = keys.get(identity(&values, &formats)?.as_slice()) else {
                        continue;
                    };
                    if fk.needs_probe(&values, &child.schema_name, &child.name)? && !contains(&values)? {
                        if parent_change {
                            return Err(super::references::still_referenced(
                                resolver, &fk, &parent, &child, &values,
                            )?);
                        }
                        return Err(super::references::missing_reference(resolver, &fk, &child, &parent, &slots, values)?);
                    }
                }
            }
        }
        Ok(())
    }
}
