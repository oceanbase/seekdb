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

//! A removable role owns independent objects. Indexes, row types and array
//! types follow their parent and never become separate DROP OWNED roots.

use super::*;
use catalog_storage::{ObjectLockKind, ObjectLockMode::AccessExclusive};
use std::collections::BTreeSet;

pub(crate) trait OwnedRecord: Record<Key = Oid> {
    fn owner(&self) -> Option<Oid>;

    fn owner_address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.key())
    }

    fn owner_dependency(&self, db: Oid) -> Option<SharedDependency> {
        let owner = self.owner().filter(|&id| id != role::SUPERUSER)?;
        let address = self.owner_address();
        Some(SharedDependency {
            _key: (i64::from(db) << 32) | i64::from(address.object_id),
            dbid: db,
            classid: address.class_id,
            objid: address.object_id,
            objsubid: 0,
            refclassid: Role::DEF.oid,
            refobjid: owner,
            deptype: "o".into(),
        })
    }
}

impl OwnedRecord for Class {
    fn owner_address(&self) -> ObjectAddress {
        self.declared_address()
    }

    fn owner(&self) -> Option<Oid> {
        (!matches!(self.relkind.as_str(), "i" | "I" | "t")).then_some(self.relowner)
    }
}

impl OwnedRecord for TypeDefinition {
    fn owner(&self) -> Option<Oid> {
        self.is_declared_scalar().then_some(self.typowner)
    }
}

impl OwnedRecord for Namespace {
    fn owner(&self) -> Option<Oid> {
        Some(self.nspowner)
    }
}

impl OwnedRecord for Proc {
    fn owner(&self) -> Option<Oid> {
        Some(self.proowner)
    }
}

impl OwnedRecord for Statistics {
    fn owner(&self) -> Option<Oid> {
        Some(self.stxowner)
    }
}

impl OwnedRecord for ForeignServer {
    fn owner(&self) -> Option<Oid> {
        Some(self.srvowner)
    }
}

impl OwnedRecord for ForeignDataWrapper {
    fn owner(&self) -> Option<Oid> {
        Some(self.fdwowner)
    }
}

impl OwnedRecord for Publication {
    fn owner(&self) -> Option<Oid> {
        Some(self.pubowner)
    }
}

impl Writer<'_> {
    pub(super) fn change_owned<T: OwnedRecord>(
        self,
        old: Option<&T>,
        new: Option<&T>,
    ) -> Result<(), Error> {
        let edge = |row: &T| row.owner_dependency(Oid(self.read.db.0));
        let before = old.and_then(edge);
        let after = new.and_then(edge);
        self.change(old, new)?;
        if before != after {
            self.change(before.as_ref(), after.as_ref())?;
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn prepare_drop_owned(&self, names: &[&str]) -> Result<Vec<ObjectAddress>, Error> {
        self.edit_owned(names, None)
    }

    pub fn reassign_owned(&self, names: &[&str], to: &str) -> Result<(), Error> {
        self.edit_owned(names, Some(to))?;
        Ok(())
    }

    // Validate every source before changing any object. A source requires
    // inherited privileges, whereas the destination requires SET ROLE.
    fn edit_owned(&self, names: &[&str], to: Option<&str>) -> Result<Vec<ObjectAddress>, Error> {
        let writer = self.writer();
        let read = writer.read;
        let mut sources = BTreeSet::new();
        for &name in names {
            let id = read.role_id(name)?;
            if !read.role_privilege(self.actor, id, "USAGE")? {
                let action = if to.is_some() { "reassign" } else { "drop" };
                return Err(Error::RolePermission(
                    format!("{action} objects"),
                    format!(
                        r#"Only roles with privileges of role "{name}" may {action} objects owned by it."#
                    ),
                ));
            }
            sources.insert(id);
        }
        let target = if let Some(name) = to {
            let id = read.role_id(name)?;
            if !read.role_privilege(self.actor, id, "SET")? {
                return Err(Error::CannotSetRole(name.into()));
            }
            Some(id)
        } else {
            None
        };
        if let Some(&id) = sources.first().filter(|&&id| id < Oid(FIRST)) {
            let action = if target.is_some() {
                "reassign ownership of"
            } else {
                "drop"
            };
            return Err(Error::PinnedOwnership(
                action,
                read.require::<Role>(id)?.rolname,
            ));
        }

        let mut roots = BTreeSet::new();
        let mut grants = BTreeSet::new();
        let mut policies = BTreeSet::new();
        for edge in read.all::<SharedDependency>()? {
            let shared_acl = edge.dbid == Oid::INVALID
                && edge.classid == Database::DEF.oid
                && edge.deptype == "a";
            if (edge.dbid != Oid(read.db.0) && !shared_acl)
                || edge.refclassid != Role::DEF.oid
                || !sources.contains(&edge.refobjid)
                || target == Some(edge.refobjid)
            {
                continue;
            }
            match edge.deptype.as_str() {
                "r" if edge.classid == Policy::DEF.oid => {
                    if target.is_none() {
                        policies.insert(edge.objid);
                        writer.remove(&edge)?;
                    }
                }
                "o" => {
                    roots.insert(ObjectAddress::whole(edge.classid, edge.objid));
                }
                "a" => {
                    grants.insert(ObjectAddress::whole(edge.classid, edge.objid));
                }
                _ => return Err(Error::InvalidCatalog),
            }
        }
        for id in policies {
            let old = read.require::<Policy>(id)?;
            self.lock_relation_path(read.require::<Class>(old.polrelid)?, AccessExclusive)?;
            let members = old.polroles.trim_matches(['{', '}']).split(',')
                .filter(|s| !sources.iter().any(|id| *s == id.to_string())).collect::<Vec<_>>();
            if members.is_empty() {
                roots.insert(ObjectAddress::whole(Policy::DEF.oid, id));
            } else {
                let mut new = old.clone();
                new.polroles = format!("{{{}}}", members.join(","));
                writer.change(Some(&old), Some(&new))?;
            }
        }
        for &object in &roots {
            self.edit_owner(object, target)?;
        }
        if target.is_none() {
            for object in grants.difference(&roots) {
                self.revoke_object_grants(*object, names)?;
            }
            // Grantor dependencies in pg_auth_members are cluster-wide.
            // Receiving membership alone does not make a role its owner.
            writer.revoke_memberships_by(&sources)?;
        }
        Ok(roots.into_iter().collect())
    }

    fn edit_owner(&self, object: ObjectAddress, target: Option<Oid>) -> Result<(), Error> {
        let writer = self.writer();
        let read = writer.read;
        let id = object.object_id;
        match object.class_id {
            kind if kind == Policy::DEF.oid && target.is_none() => {}
            kind if kind == Class::DEF.oid => {
                let row = self.lock_relation_path(read.require::<Class>(id)?, AccessExclusive)?;
                if let Some(owner) = target {
                    writer.transfer_relation(row, owner)?;
                }
            }
            kind if kind == TypeDefinition::DEF.oid => {
                let row = read.require::<TypeDefinition>(id)?;
                if row.typtype == "c" {
                    let class = read.require::<Class>(row.typrelid)?;
                    if class.declared_address() != object {
                        return Err(Error::InvalidCatalog);
                    }
                    let class = self.lock_relation_path(class, AccessExclusive)?;
                    if let Some(owner) = target {
                        writer.transfer_relation(class, owner)?;
                    }
                    return Ok(());
                }
                self.lock_record(&row, ObjectLockKind::Type, AccessExclusive)?;
                if row.typtype == "r" {
                    let multi = read.require::<RangeDefinition>(id)?.rngmultitypid;
                    self.lock_scalar_type(&self.bound_type(multi)?, AccessExclusive)?;
                }
                if let Some(owner) = target {
                    writer.transfer_type(id, owner)?;
                }
            }
            kind if kind == Proc::DEF.oid => {
                self.edit_record_owner::<Proc>(
                    id,
                    ObjectLockKind::Procedure,
                    target,
                    |p, owner| p.proowner = owner,
                )?;
            }
            kind if kind == Namespace::DEF.oid => {
                self.edit_record_owner::<Namespace>(
                    id,
                    ObjectLockKind::Namespace,
                    target,
                    |ns, owner| ns.nspowner = owner,
                )?;
            }
            // Defaults describe a creator's future objects. They remain
            // with that creator even if existing objects change owners.
            kind if kind == DefaultAcl::DEF.oid => {}
            kind if kind == Statistics::DEF.oid => {
                let row = self.lock_statistics(id)?;
                if let Some(owner) = target {
                    let mut next = row.clone();
                    next.stxowner = owner;
                    writer.change_owned(Some(&row), Some(&next))?;
                }
            }
            kind if kind == ForeignServer::DEF.oid => {
                let row = read.require::<ForeignServer>(id)?;
                self.lock_record(&row, ObjectLockKind::SchemaMember, AccessExclusive)?;
                if let Some(owner) = target {
                    let mut next = row.clone();
                    next.srvowner = owner;
                    writer.change_owned(Some(&row), Some(&next))?;
                }
            }
            kind if kind == ForeignDataWrapper::DEF.oid => {
                let row = read.require::<ForeignDataWrapper>(id)?;
                self.lock_record(&row, ObjectLockKind::SchemaMember, AccessExclusive)?;
                if let Some(owner) = target {
                    let mut next = row.clone();
                    next.fdwowner = owner;
                    writer.change_owned(Some(&row), Some(&next))?;
                }
            }
            kind if kind == Publication::DEF.oid => {
                let row = read.require::<Publication>(id)?;
                self.lock_record(&row, ObjectLockKind::Publication, AccessExclusive)?;
                if let Some(owner) = target {
                    let mut next = row.clone();
                    next.pubowner = owner;
                    writer.change_owned(Some(&row), Some(&next))?;
                }
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(())
    }

    fn edit_record_owner<T: OwnedRecord + AclRecord>(
        &self,
        id: Oid,
        kind: ObjectLockKind,
        target: Option<Oid>,
        assign: impl FnOnce(&mut T, Oid),
    ) -> Result<(), Error> {
        let writer = self.writer();
        let old = writer.read.require::<T>(id)?;
        self.lock_record(&old, kind, AccessExclusive)?;
        if let Some(owner) = target {
            let mut next = old.clone();
            assign(&mut next, owner);
            writer.transfer_acl(&old, &mut next)?;
            writer.change_owned(Some(&old), Some(&next))?;
        }
        Ok(())
    }
}
