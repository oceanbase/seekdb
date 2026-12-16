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

//! Check the proposed record descriptor before publishing new attributes.
//! Container types propagate layout dependencies. Stored values stop ALTER,
//! while a routine signature alone follows the unchanged type OID.
use super::*;
use catalog_storage::ObjectLockMode::{AccessExclusive, AccessShare};
use query::codec::{self, RecordFields};

/// Only a function call can lead here. Direct dependencies on the stored
/// record type still block ALTER. A key, a predicate and multiple functions
/// can all lead to the same index. Rebuild it once per statement.
#[derive(Default)]
pub struct RecordIndexes(BTreeMap<Oid, BTreeSet<Oid>>);

impl RecordIndexes {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn merge(&mut self, other: Self) {
        for (owner, indexes) in other.0 {
            self.0.entry(owner).or_default().extend(indexes);
        }
    }

    /// The owning tables were locked during planning. Reopen by OID only
    /// after every layout change is visible in the transaction snapshot.
    pub fn stage(self, edit: &CatalogEdit<'_>) -> Result<Vec<(TableEdit, Vec<Oid>)>, Error> {
        let writer = edit.writer();
        let read = writer.read;
        let mut leaves = Vec::new();
        for (oid, indexes) in self.0 {
            let owner = read.require::<Class>(oid)?;
            if owner.relkind == "p" {
                // A partitioned index has no physical root. Keep its key
                // types and operator classes in step with the leaf indexes.
                let schema = read.column_schema(&owner)?;
                for id in indexes {
                    let entry = read.require::<IndexEntry>(id)?;
                    let keys = read.index_parts(&entry)?;
                    writer.refresh_index_attributes(&entry, &keys.parts, &schema)?;
                }
                let mut next = owner.clone();
                next._revision = owner._revision.checked_add(1).ok_or(Error::IdExhausted)?;
                writer.change(Some(&owner), Some(&next))?;
            } else {
                let ns = read.require::<Namespace>(owner.relnamespace)?;
                leaves.push((
                    edit.open_locked(owner, &ns.nspname)?,
                    indexes.into_iter().collect(),
                ));
            }
        }
        Ok(leaves)
    }
}

impl CatalogEdit<'_> {
    pub(super) fn validate_record_layout(
        &self,
        class: &Class,
        schema: &VersionedColumns,
        direct: Vec<Dependency>,
        changed: &BTreeSet<i64>,
    ) -> Result<RecordIndexes, Error> {
        let r = self.writer().read;
        let fields = RecordFields {
            relation: class.oid,
            slots: schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .map(|c| {
                    if !c.lifetime.contains(schema.generation) {
                        return Ok(None);
                    }
                    c.definition
                        .sql_type
                        .clone()
                        .map(Some)
                        .ok_or(Error::InvalidCatalog)
                })
                .collect::<Result<_, _>>()?,
        };
        let projected = r.resolver().projecting_record(class.reltype, &fields);
        let mut routines = BTreeSet::new();
        let mut seen = BTreeSet::from([class.reltype]);
        let mut pending = vec![direct];
        while let Some(deps) = pending.pop() {
            for dep in deps {
                if dep.classid == Operator::DEF.oid {
                    continue;
                }
                if dep.classid == Proc::DEF.oid {
                    routines.insert(dep.objid);
                    continue;
                }
                if dep.classid == Class::DEF.oid && dep.objsubid > 0 {
                    let owner = r.require::<Class>(dep.objid)?;
                    if matches!(owner.relkind.as_str(), "c" | "v") {
                        if seen.insert(owner.reltype) {
                            let owner = self.lock_relation_path(owner, AccessShare)?;
                            pending.push(r.record_dependents(owner.reltype)?);
                        }
                        continue;
                    }
                }
                if let Some(object) = r.record_user(&dep)? {
                    return Err(record_in_use(class, object));
                }
                return Err(Error::DependentObjects);
            }
        }

        // A field selection can reference the column via a function result,
        // with no whole-type dependency on the stored expression itself.
        for number in changed {
            for dep in r.incoming(ObjectAddress::column(class.oid, *number)?)? {
                if dep.classid == Proc::DEF.oid {
                    routines.insert(dep.objid);
                }
            }
        }
        let mut indexes = RecordIndexes::default();
        for oid in routines {
            // Pair with lock_references when another transaction installs a
            // new consumer. Reloading a program cannot repair an old index key
            // or revalidate values already accepted by a CHECK constraint.
            self.lock_procedure(oid, AccessExclusive)?;
            for dep in r.incoming(ObjectAddress::procedure(oid))? {
                if dep.classid == Class::DEF.oid && dep.objsubid == 0 {
                    if let Some(index) = r.get::<IndexEntry>(dep.objid)? {
                        // The local table rewrite owns its own indexes. Avoid
                        // competing with it or publishing an obsolete program.
                        if index.indrelid != class.oid
                            && index.indisexclusion == 0
                            && (index.indexprs.is_some() || index.indpred.is_some())
                        {
                            indexes
                                .0
                                .entry(index.indrelid)
                                .or_default()
                                .insert(dep.objid);
                            continue;
                        }
                    }
                }
                if let Some(object) = r.record_user(&dep)? {
                    return Err(record_in_use(class, object));
                }
            }
            let proc = r.require::<Proc>(oid)?;
            // Check the stored body as written before interpreting a failure
            // against the proposed layout as a dependency conflict.
            r.resolver().load_function(proc.clone())?;
            match projected.load_function(proc) {
                Ok(_) => {}
                Err(Error::InvalidCatalog) => {
                    let label = r.resolver().object_name(Oid::REGPROCEDURE, oid)?;
                    return Err(record_in_use(class, format!("function {label}")));
                }
                Err(err) => return Err(err),
            }
        }
        for (&owner, ids) in &indexes.0 {
            let table = r.require::<Class>(owner)?;
            self.lock_relation_path(table, AccessExclusive)?;
            for &id in ids {
                let index = r.require::<IndexEntry>(id)?;
                for data in [index.indexprs, index.indpred].into_iter().flatten() {
                    match codec::decode_expressions(owner, data.as_bytes(), &projected) {
                        Ok(_) => {}
                        Err(codec::Error::Catalog(e)) => return Err(e),
                        Err(_) => {
                            let name = r.require::<Class>(id)?.relname;
                            return Err(record_in_use(class, format!("index {name}")));
                        }
                    }
                }
            }
        }
        Ok(indexes)
    }
}
