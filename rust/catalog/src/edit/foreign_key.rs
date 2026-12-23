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

mod partitions;
use super::*;
use sql_types::postgres::acl::Privileges;
use crate::{ForeignKey, ForeignKeySpec};
use catalog_storage::ObjectLockMode::ShareRowExclusive;
use std::collections::BTreeSet;

fn attributes(read: Reader<'_>, rel: Oid, names: &[impl AsRef<str>]) -> Result<Vec<Attribute>, Error> {
    let attrs = read.attributes(rel)?;
    let mut seen = BTreeSet::new();
    names
        .iter()
        .map(|name| {
            let name = name.as_ref();
            if crate::is_system_column(name.as_bytes()) {
                return Err(Error::ForeignSystemColumn);
            }
            if !seen.insert(name) {
                return Err(Error::DuplicateColumn);
            }
            attrs
                .iter()
                .find(|a| a.attname == name && a.attisdropped == 0)
                .cloned()
                .ok_or_else(|| Error::MissingForeignColumn(name.into()))
        })
        .collect()
}

fn array(keys: &[Attribute]) -> String {
    format!(
        "{{{}}}",
        keys.iter()
            .map(|a| a.attnum.to_string())
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn check_types(read: Reader<'_>, path: crate::SearchPath<'_>, conname: &str, cols: &[Attribute], target: &[Attribute]) -> Result<(), Error> {
    if cols.is_empty() || cols.len() != target.len() {
        return Err(Error::ForeignKeyArity);
    }

    for (a, b) in cols.iter().zip(target) {
        if a._virtual != 0 || b._virtual != 0 {
            return Err(Error::UnsupportedConstraint);
        }
        if a.atttypid == b.atttypid {
            if a.attcollation != b.attcollation {
                return Err(Error::UnsupportedConstraint);
            }
            continue;
        }
        if read.implicit_reference_cast(a.atttypid, b.atttypid)?.is_some() { continue; }
        if !a.atttypid.is_builtin() {
            if let Some(cast) = read.cast_by_types(a.atttypid,b.atttypid)? {
                if cast.castcontext == sql_types::postgres::routines::Coercion::Implicit && cast.compatible_io(read)? { continue; }
            }
        }
        let base = |mut id: Oid| -> Result<Oid, Error> {
            while id.as_builtin().is_none() {
                let ty = read.require::<TypeDefinition>(id)?;
                if ty.typtype == "e" { break; }
                if ty.typtype != "d" { return Err(Error::UnsupportedConstraint); }
                id = ty.typbasetype;
            }
            Ok(id)
        };
        let source = base(a.atttypid)?;
        let target = base(b.atttypid)?;
        // Comparison follows the referenced index's operator family.
        if source != target && !matches!((source, target),
            (Oid::INT2 | Oid::INT4 | Oid::INT8, Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)
            | (Oid::TEXT | Oid::VARCHAR, Oid::TEXT | Oid::VARCHAR)
            | (Oid::INT2_ARRAY, Oid::INT4_ARRAY | Oid::INT8_ARRAY)
            | (Oid::INT4_ARRAY, Oid::INT8_ARRAY)) {
            return Err(Error::IncompatibleForeignKey {
                constraint: conname.into(),
                columns: Box::new((
                    a.attname.clone(), b.attname.clone(),
                    read.resolver().with_search_path(path).format_type(source, None)?,
                    read.resolver().with_search_path(path).format_type(target, None)?,
                )),
            });
        }
    }
    Ok(())
}

impl CatalogEdit<'_> {
    /// Changing the child's foreign key also changes triggers on the
    /// parent, without requiring ownership of that parent.
    pub fn lock_referenced_for_change(&self, id: Oid) -> Result<String, Error> {
        let parent = self.writer().read.require::<Class>(id)?;
        Ok(self.lock_resolved(parent, catalog_storage::ObjectLockMode::AccessExclusive, None)?.relname)
    }

    /// ATTACH can introduce unchecked rows, DETACH can remove a referenced key.
    pub fn membership_foreign_keys(
        &self, table: Oid, attaching: bool,
    ) -> Result<Vec<ForeignKey>, Error> {
        let read = self.writer().read;
        let root = read.require::<Class>(table)?;
        let mut keys = Vec::new();
        for class in std::iter::once(root.clone()).chain(read.partition_parents(&root)?) {
            for fk in self.catalog.foreign_keys(self.snapshot, class.oid)? {
                if (attaching && fk.child == class.oid && read.require::<Constraint>(fk.oid)?.convalidated != 0)
                    || (!attaching && fk.parent == class.oid) {
                    keys.push(fk);
                }
            }
        }
        self.lock_foreign_relations(&keys.iter().map(|key| key.oid).collect())?;
        Ok(keys)
    }

    /// Both ends can be part of the same ALTER. Freeze the other writers
    /// before publication and resolve column identities only afterwards.
    pub fn lock_foreign_relations(&self, ids: &BTreeSet<Oid>) -> Result<(), Error> {
        let mut tables = BTreeSet::new();
        for id in ids {
            let row = self.writer().read.require::<Constraint>(*id)?;
            tables.extend([row.conrelid, row.confrelid]);
        }
        for table in tables {
            self.catalog.lock_relation(self.tx, table, ShareRowExclusive, false)?;
        }
        Ok(())
    }

    pub fn rebind_foreign_keys(&self, ids: &BTreeSet<Oid>) -> Result<Vec<ForeignKey>, Error> {
        let read = self.writer().read;
        let attributes = |rel: Oid, encoded: &str| -> Result<Vec<Attribute>, Error> {
            crate::foreign_key::numbers(encoded)?.into_iter()
                .map(|n| read.require::<Attribute>((i64::from(rel) << 16) | n))
                .collect()
        };
        let mut checks = Vec::new();
        for id in ids {
            // DROP CONSTRAINT in the same ALTER takes precedence.
            let Some(row) = read.get::<Constraint>(*id)? else { continue };
            let cols = attributes(row.conrelid, &row.conkey)?;
            let target = attributes(row.confrelid, row.confkey.as_deref().ok_or(Error::InvalidCatalog)?)?;
            check_types(read, self.path, &row.conname, &cols, &target)?;
            if row.convalidated != 0 {
                checks.push(read.foreign_key(&row)?);
            }
        }
        Ok(checks)
    }

    pub fn stage_foreign_key(
        &self,
        name: TableName<'_>,
        key: &ForeignKeySpec<'_>,
    ) -> Result<ForeignKey, Error> {
        let child = self.lock_definition(name, &["r", "p"], ShareRowExclusive)?;
        let parent = self.lock_checked(key.referenced, &["r", "p"], ShareRowExclusive, |_| Ok(()))?;
        let access = self.writer().read.column_access(&parent, self.actor, Privileges::REFERENCES, false)?;
        for root in [&child, &parent] {
            if root.relkind == "p" {
                self.lock_hierarchy(root.clone(), ShareRowExclusive)?;
            }
        }
        if let Some(message) = crate::foreign_key::persistence_error(&child.relpersistence, &parent.relpersistence) {
            return Err(Error::ForeignKeyPersistence(message.into()));
        }
        let w = self.writer();
        let cols = attributes(w.read, child.oid, &key.columns)?;
        let delete_columns = attributes(w.read, child.oid, &key.delete_columns)?;
        for column in &delete_columns {
            if !cols.iter().any(|c| c.attnum == column.attnum) {
                return Err(Error::ForeignActionColumn(column.attname.clone()));
            }
        }
        for column in cols.iter().filter(|column| !column.attgenerated.is_empty()) {
            use crate::ReferenceAction::{Cascade, SetDefault, SetNull};
            if matches!(key.update, Cascade | SetDefault | SetNull) {
                return Err(Error::GeneratedAction("UPDATE"));
            }
            if matches!(key.delete, SetDefault | SetNull) {
                return Err(Error::GeneratedAction("DELETE"));
            }
            if column.attgenerated == "v" {
                return Err(Error::VirtualForeignKey);
            }
        }
        let mut target = attributes(w.read, parent.oid, &key.referenced_columns)?;
        let requested = target.iter().map(|a| a.attnum).collect::<BTreeSet<_>>();
        let mut found = None;
        let mut deferrable = false;
        for idx in w.read.children::<IndexEntry>(Oid(2678), parent.oid)? {
            if idx.indisunique == 0
                || idx.indisvalid == 0
                || idx.indpred.is_some()
                || idx.indexprs.is_some()
            {
                continue;
            }
            let nums = idx
                .indkey
                .split_whitespace()
                .take(usize::try_from(idx.indnkeyatts)?)
                .map(|n| n.parse::<i64>().map_err(|_| Error::InvalidCatalog))
                .collect::<Result<Vec<_>, _>>()?;
            if requested.is_empty() {
                if idx.indisprimary == 0 {
                    continue;
                }
                for n in nums {
                    target.push(
                        w.read
                            .require::<Attribute>((i64::from(parent.oid) << 16) | n)?,
                    );
                }
            } else if nums.len() != requested.len() || !nums.iter().all(|n| requested.contains(n)) {
                continue;
            }
            if idx.indimmediate == 0 {
                deferrable = true;
                continue;
            }
            found = Some(idx.indexrelid);
            break;
        }
        let index = found.ok_or_else(|| if deferrable {
            let kind = if requested.is_empty() { "primary key" } else { "unique constraint" };
            Error::DeferredReference(kind, parent.relname.clone())
        } else if requested.is_empty() {
            Error::MissingPrimaryKey(parent.relname.clone())
        } else {
            Error::InvalidForeignKey(parent.relname.clone())
        })?;
        if let Some(access) = access {
            for attr in &target {
                access.require(attr._id.try_into()?, Privileges::REFERENCES)?;
            }
        }
        self.catalog.lock_relation(self.tx, index, catalog_storage::ObjectLockMode::AccessShare, false)?;
        let conname = if let Some(name) = key.name {
            w.object_name(&child, name, false, NameScope::Constraint)?
        } else {
            let fields = key.columns.join("_");
            let mut suffix = 0u64;
            loop {
                let label = if suffix == 0 { "fkey".to_string() } else { format!("fkey{suffix}") };
                let name = generated_name(&child.relname, &fields, &label);
                if !w.read.named::<Constraint>(Oid(2664), &name)?.iter().any(|c| c.connamespace == child.relnamespace) {
                    break name;
                }
                suffix = suffix.checked_add(1).ok_or(Error::IdExhausted)?;
            }
        };
        check_types(w.read, self.path, &conname, &cols, &target)?;
        let (condeferrable, condeferred) = key.timing.flags();
        let c = Constraint {
            oid: w.oid()?,
            conname,
            connamespace: child.relnamespace,
            contype: "f".into(),
            conrelid: child.oid,
            conindid: index,
            condeferrable,
            condeferred,
            conperiod: 0, conenforced: key.state.enforced().into(),
            convalidated: key.state.validated().into(),
            conparentid: Oid::INVALID,
            confrelid: parent.oid,
            confkey: Some(array(&target)),
            confupdtype: key.update.code().into(),
            confdeltype: key.delete.code().into(),
            confdelsetcols: (!delete_columns.is_empty()).then(|| array(&delete_columns)),
            confmatchtype: if key.match_full { "f" } else { "s" }.into(),
            contypid: Oid::INVALID, conexclop: None, conkey: array(&cols),
            connoinherit: (child.relkind != "p").into(),
            conislocal: 1,
            coninhcount: 0,
            conbin: None,
        };
        w.insert(&c)?;
        for edge in c.foreign_dependencies()? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        if key.state.enforced() {
            w.install_foreign_triggers(&c, &child, &parent, None)?;
        }
        self.extend_foreign_key(&c, &child, &parent)?;
        w.read.foreign_key(&c)
    }

    /// Both relations are locked by the ALTER planner. Validation is queued
    /// only for the transition from disabled to enabled. In particular,
    /// ENFORCED alone must not validate an already enforced NOT VALID key.
    pub fn alter_foreign_key(
        &self,
        id: Oid,
        timing: Option<crate::ConstraintTiming>,
        enforced: Option<bool>,
    ) -> Result<Option<ForeignKey>, Error> {
        let w = self.writer();
        let row = w.read.require::<Constraint>(id)?;
        if row.contype != "f" {
            return Err(Error::WrongObjectType);
        }
        if row.conparentid != Oid::INVALID {
            let mut root = w.read.require::<Constraint>(row.conparentid)?;
            while root.conparentid != Oid::INVALID {
                root = w.read.require::<Constraint>(root.conparentid)?;
            }
            return Err(Error::DerivedForeignKey {
                name: row.conname,
                table: w.read.require::<Class>(row.conrelid)?.relname,
                root: Box::new((root.conname, w.read.require::<Class>(root.conrelid)?.relname)),
            });
        }
        let mut next = row.clone();
        if let Some(timing) = timing {
            (next.condeferrable, next.condeferred) = timing.flags();
        }
        if let Some(enabled) = enforced {
            next.set_enforcement(enabled);
        }
        if next == row {
            return Ok(None);
        }
        self.update_foreign_branch(&row, &next, None)?;
        if row.conenforced == 0 && next.conenforced != 0 {
            return Ok(Some(w.read.foreign_key(&next)?));
        }
        Ok(None)
    }

    fn update_foreign_branch(
        &self, row: &Constraint, next: &Constraint, owner: Option<&Constraint>,
    ) -> Result<(), Error> {
        let w = self.writer();
        w.change(Some(row), Some(next))?;
        // A newly enforced child must be able to find its parent trigger.
        if row.conenforced == 0 && next.conenforced != 0 {
            let child = w.read.require::<Class>(row.conrelid)?;
            let parent = w.read.require::<Class>(row.confrelid)?;
            w.install_foreign_triggers(next, &child, &parent, owner)?;
        }
        // A check-side child shares the target relation with its owner.
        // An action-side child shares the referencing relation instead.
        for (index, relation) in [(Oid(2665), row.conrelid), (Oid(5003), row.confrelid)] {
            for child in w.read.children::<Constraint>(index, relation)? {
                if child.conparentid != row.oid { continue; }
                let mut updated = child.clone();
                updated.conenforced = next.conenforced;
                if row.convalidated != next.convalidated || row.conenforced != next.conenforced {
                    updated.convalidated = next.convalidated;
                }
                updated.condeferrable = next.condeferrable;
                updated.condeferred = next.condeferred;
                if child != updated {
                    self.update_foreign_branch(&child, &updated, Some(next))?;
                }
            }
        }
        // Validating a subtree changes constraint state but leaves its triggers intact.
        if (row.conenforced, row.condeferrable, row.condeferred)
            == (next.conenforced, next.condeferrable, next.condeferred)
        {
            return Ok(());
        }
        if row.conenforced != 0 {
            let triggers = w.read.children::<Trigger>(Oid(2699), row.oid)?;
            for spec in row.foreign_triggers(owner)? {
                let old = triggers.iter().find(|t| t.tgfoid == spec.function).ok_or(Error::InvalidCatalog)?;
                if next.conenforced == 0 {
                    w.remove_object(ObjectAddress::whole(Trigger::DEF.oid, old.oid))?;
                } else {
                    let mut new = spec.row(next, old.oid);
                    new.tgparentid = old.tgparentid;
                    new.tgenabled.clone_from(&old.tgenabled);
                    new.tgname.clone_from(&old.tgname);
                    if *old != new {
                        w.change(Some(old), Some(&new))?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn stage_foreign_validation(&self, id: Oid) -> Result<Option<ForeignKey>, Error> {
        let w = self.writer();
        let row = w.read.require::<Constraint>(id)?;
        if row.contype != "f" {
            return Err(Error::WrongObjectType);
        }
        if row.conenforced == 0 {
            return Err(Error::CheckNotEnforced);
        }
        if row.convalidated != 0 {
            return Ok(None);
        }
        self.catalog.lock_relation(self.tx, row.confrelid, catalog_storage::ObjectLockMode::RowShare, false)?;
        let key = w.read.foreign_key(&row)?;
        let mut next = row.clone();
        next.convalidated = 1;
        self.update_foreign_branch(&row, &next, None)?;
        Ok(Some(key))
    }

    pub(super) fn check_foreign_persistence(&self, table: &Class, unlogged: bool) -> Result<(), Error> {
        let read = self.writer().read;
        // Moving to unlogged can invalidate incoming references. Moving to
        // logged can invalidate outgoing ones. Both ends of a self FK move.
        let index = if unlogged { Oid(5003) } else { Oid(2665) };
        let mut others = BTreeSet::new();
        for constraint in read.children::<Constraint>(index, table.oid)? {
            if constraint.contype == "f" && constraint.confrelid != constraint.conrelid {
                others.insert(if unlogged { constraint.conrelid } else { constraint.confrelid });
            }
        }
        for oid in others {
            let other = self.lock_resolved(read.require::<Class>(oid)?, catalog_storage::ObjectLockMode::AccessShare, None)?;
            let (child, parent, to, from) = if unlogged {
                (other.relpersistence.as_str(), "u", "unlogged", "logged")
            } else {
                ("p", other.relpersistence.as_str(), "logged", "unlogged")
            };
            if crate::foreign_key::persistence_error(child, parent).is_some() {
                return Err(Error::ForeignKeyPersistence(format!(
                    r#"could not change table "{}" to {to} because it references {from} table "{}""#,
                    table.relname, other.relname,
                )));
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    fn install_foreign_trigger(
        self, key: &Constraint, spec: crate::foreign_key::ReferenceTrigger, read: Reader<'_>,
    ) -> Result<(), Error> {
        let mut trigger = spec.row(key, self.oid()?);
        trigger.tgparentid = read.foreign_trigger_parent(key.conparentid, spec.function)?;
        self.insert(&trigger)?;
        self.record_dependency(
            ObjectAddress::whole(Trigger::DEF.oid, trigger.oid),
            ObjectAddress::constraint(key.oid),
            DependencyKind::Internal,
        )
    }

    fn install_foreign_triggers(self, key: &Constraint, child: &Class, parent: &Class, owner: Option<&Constraint>) -> Result<(), Error> {
        let snapshot = self.tx.view()?;
        let read = Reader { snapshot: snapshot.as_ref(), ..self.read };
        for spec in key.foreign_triggers(owner)? {
            self.install_foreign_trigger(key, spec, read)?;
        }
        for table in std::iter::once(child).chain((child.oid != parent.oid).then_some(parent)) {
            if owner.is_some_and(|root| table.oid == root.conrelid || table.oid == root.confrelid) {
                continue;
            }
            if table.relhastriggers == 0 {
                let mut next = table.clone();
                next.relhastriggers = 1;
                self.change(Some(table), Some(&next))?;
            }
        }
        Ok(())
    }
}
