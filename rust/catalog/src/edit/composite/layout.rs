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
    pub(in crate::edit) fn include_index(
        &mut self,
        read: Reader<'_>,
        dep: &Dependency,
        rewriting: Option<Oid>,
    ) -> Result<bool, Error> {
        if dep.classid != Class::DEF.oid || dep.objsubid != 0 {
            return Ok(false);
        }
        let Some(index) = read.get::<IndexEntry>(dep.objid)? else {
            return Ok(false);
        };
        if Some(index.indrelid) == rewriting || index.indisexclusion != 0
            || (index.indexprs.is_none() && index.indpred.is_none())
        {
            return Ok(false);
        }
        self.0.entry(index.indrelid).or_default().insert(dep.objid);
        Ok(true)
    }

    /// Unlike a layout change, rebuilding can also repair an exclusion index.
    pub(in crate::edit) fn include_stale(&mut self, read: Reader<'_>, dep: &Dependency) -> Result<(), Error> {
        let id = if dep.classid == Constraint::DEF.oid {
            let constraint = read.require::<Constraint>(dep.objid)?;
            if constraint.contype != "x" { return Ok(()); }
            constraint.conindid
        } else if dep.classid == Class::DEF.oid && dep.objsubid == 0 {
            dep.objid
        } else {
            return Ok(());
        };
        if let Some(index) = read.get::<IndexEntry>(id)? {
            self.0.entry(index.indrelid).or_default().insert(id);
        }
        Ok(())
    }

    pub(in crate::edit) fn lock_owners(&self, edit: &CatalogEdit<'_>) -> Result<(), Error> {
        let r = edit.writer().read;
        for &owner in self.0.keys() {
            edit.lock_relation_path(r.require::<Class>(owner)?, AccessExclusive)?;
        }
        Ok(())
    }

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
                let table = edit.open_locked(owner, &ns.nspname)?;
                // Another function of the same index can still need its
                // owner. Changing that one rebuilds the index.
                let ids = indexes.into_iter()
                    .filter(|id| !table.table().indexes.iter().any(|index| index.oid == *id && index.uses_owner_function()))
                    .collect::<Vec<_>>();
                if !ids.is_empty() { leaves.push((table, ids)); }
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
        // A field selection can reference the column via a function result,
        // with no whole-type dependency on the stored expression itself.
        for number in changed {
            for dep in r.incoming(ObjectAddress::column(class.oid, *number)?)? {
                if dep.classid == Proc::DEF.oid {
                    routines.insert(dep.objid);
                } else if dep.classid == Class::DEF.oid && dep.objsubid == 0
                    && dep.objid != class.oid
                {
                    // An external partition expression can depend on both
                    // the selected field and the composite constant. The
                    // field is checked first, before whole-type consumers.
                    let owner = r.require::<Class>(dep.objid)?;
                    if owner.relkind == "p" {
                        let attr = r.require::<Attribute>((i64::from(class.oid) << 16) | number)?;
                        if attr.attgenerated == "v" {
                            return Err(record_in_use(class, format!("table {}", owner.relname)));
                        }
                        return Err(Error::UnexpectedColumnDependent(owner.relname));
                    }
                }
            }
        }
        let mut seen = BTreeSet::from([class.reltype]);
        let mut pending = vec![direct];
        while let Some(deps) = pending.pop() {
            for dep in deps {
                if dep.classid == Operator::DEF.oid || dep.classid == Cast::DEF.oid {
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

        let mut indexes = RecordIndexes::default();
        for oid in routines {
            // Pair with lock_references when another transaction installs a
            // new consumer. Reloading a program cannot repair an old index key
            // or revalidate values already accepted by a CHECK constraint.
            self.lock_procedure(oid, AccessExclusive)?;
            let proc = r.require::<Proc>(oid)?;
            let resolver = r.resolver().with_search_path(self.path);
            let (_, body, mut stored) = resolver.function_program(&proc)?;
            if proc.prosqlbody.is_some() {
                stored.merge(body);
            }
            // Defaults and SQL-standard bodies store analyzed expressions.
            // Only their own references pin a layout, not the signature.
            let conflict = || -> Result<Error, Error> {
                let label = resolver.object_name(Oid::REGPROCEDURE, oid)?;
                Ok(record_in_use(class, format!("function {label}")))
            };
            if !stored.row_types.is_disjoint(&seen)
                || stored.relations.get(&class.oid).is_some_and(|numbers|
                    numbers.iter().any(|&n| changed.contains(&i64::from(n))))
            {
                return Err(conflict()?);
            }
            for dep in r.incoming(ObjectAddress::procedure(oid))? {
                // A view calling the function keeps the procedure OID.
                // Its own stored constants are checked as direct uses above.
                if dep.classid == Rewrite::DEF.oid {
                    continue;
                }
                if indexes.include_index(r, &dep, Some(class.oid))? {
                    continue;
                }
                if let Some(object) = r.record_user(&dep)? {
                    return Err(record_in_use(class, object));
                }
            }
            match projected.load_function(proc) {
                Ok(_) => {}
                Err(Error::InvalidCatalog) => return Err(conflict()?),
                Err(err) => return Err(err),
            }
        }
        indexes.lock_owners(self)?;
        for (&owner, ids) in &indexes.0 {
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
