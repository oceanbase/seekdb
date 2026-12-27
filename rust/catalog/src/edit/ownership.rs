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
use std::collections::{BTreeMap, BTreeSet};

pub(crate) trait OwnedRecord: Record<Key = Oid> {
    fn owner(&self) -> Option<Oid>;

    fn owner_address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.key())
    }

    fn dependency_key(&self) -> i64 {
        i64::from(self.key())
    }

    fn owner_dependency(&self, db: Oid) -> Option<SharedDependency> {
        let owner = self.owner().filter(|&id| id != role::SUPERUSER)?;
        let address = self.owner_address();
        Some(SharedDependency {
            _key: (i64::from(db) << 32) | self.dependency_key(),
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
        // Built-in schemas have fixed owners checked by bootstrap. They
        // never participate in DROP OWNED or REASSIGN OWNED.
        (self.oid >= Oid(FIRST)).then_some(self.nspowner)
    }
}

impl OwnedRecord for Extension {
    fn owner(&self) -> Option<Oid> {
        Some(self.extowner)
    }
}

impl OwnedRecord for LargeObjectMetadata {
    fn owner(&self) -> Option<Oid> { Some(self.lomowner) }
    fn owner_address(&self) -> ObjectAddress { self.acl_address() }
    // An explicit lo_create OID is independent of the shared-dependency allocator.
    fn dependency_key(&self) -> i64 { self._dependency }
}

impl OwnedRecord for Proc {
    fn owner(&self) -> Option<Oid> {
        Some(self.proowner)
    }
}

impl OwnedRecord for Operator {
    fn owner(&self) -> Option<Oid> { Some(self.oprowner) }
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

impl Reader<'_> {
    pub(crate) fn check_owned_source(self, actor: Oid, source: Oid, name: &str, action: &str) -> Result<(), Error> {
        if !self.role_privilege(actor, source, "USAGE")? {
            return Err(Error::RolePermission(format!("{action} objects"),
                format!(r#"Only roles with privileges of role "{name}" may {action} objects owned by it."#)));
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn owned_objects(&self, source: Oid, owner: Oid) -> Result<Vec<ObjectAddress>, Error> {
        let read = self.writer().read;
        if source < Oid(FIRST) {
            return Err(Error::PinnedOwnership("reassign ownership of", read.require::<Role>(source)?.rolname));
        }
        if source == owner {
            return Ok(Vec::new());
        }
        let mut objects = Vec::new();
        for edge in read.all::<SharedDependency>()? {
            let shared_database = edge.dbid == Oid::INVALID && edge.classid == Database::DEF.oid;
            if (edge.dbid == Oid(read.db.0) || shared_database)
                && edge.refclassid == Role::DEF.oid && edge.refobjid == source && edge.deptype == "o"
            {
                objects.push(ObjectAddress::whole(edge.classid, edge.objid));
            }
        }
        Ok(objects)
    }

    pub fn change_type_owner(&self, oid: Oid, domain: bool, target: &str) -> Result<(), Error> {
        let object = self.lock_owned_type(oid, domain)?;
        let ty = self.bound_type(oid)?;
        let read = self.writer().read;
        let owner = read.role_id(target)?;
        if owner == ty.typowner {
            return Ok(());
        }
        if !read.role_privilege(self.actor, owner, "SET")? {
            return Err(Error::CannotSetRole(target.into()));
        }
        if !read.schema_access(owner, ty.typnamespace, sql_types::postgres::acl::Privileges::CREATE)? {
            let schema = read.require::<Namespace>(ty.typnamespace)?;
            return Err(Error::RelationPermission("schema", schema.nspname));
        }
        self.reassign_object(object, owner)
    }

    pub fn reassign_object(&self, object: ObjectAddress, owner: Oid) -> Result<(), Error> {
        let writer = self.writer();
        if object.class_id == Database::DEF.oid {
            let db = writer.read.require::<Database>(object.object_id)?;
            return writer.transfer_database(self.actor, db, owner);
        }
        self.edit_owner(object, Some(owner))
    }
}

impl DatabaseCatalog<'_> {
    pub fn prepare_drop_owned(
        &self, tx: &impl catalog_storage::SchemaChange, actor: Oid, path: crate::SearchPath<'_>, names: &[&str],
    ) -> error::Result<Vec<ObjectAddress>> {
        let snapshot = tx.view()?;
        let edit = self.edit(tx, snapshot.as_ref()).with_search_path(path).as_role(actor)?;
        let read = edit.writer().read;
        // DropOwnedObjects binds and checks the entire list before shdepDropOwned
        // opens a separate dependency scan for each role, in command order.
        let mut sources = Vec::with_capacity(names.len());
        for &name in names {
            let id = read.role_id(name)?;
            read.check_owned_source(actor, id, name, "drop")?;
            sources.push(id);
        }
        let mut roots = BTreeSet::new();
        for source in sources {
            let snapshot = tx.view()?;
            let edit = self.edit(tx, snapshot.as_ref()).with_search_path(path).as_role(actor)?;
            let writer = edit.writer();
            let read = writer.read;
            if source < Oid(FIRST) {
                return Err(Error::PinnedOwnership("drop", read.require::<Role>(source)?.rolname).into());
            }
            let (owners, mut grants, policies) = read.drop_owned_dependencies(source)?;
            for edge in policies {
                let old = read.require::<Policy>(edge.objid)?;
                edit.lock_relation_path(read.require::<Class>(old.polrelid)?, AccessExclusive)?;
                writer.remove(&edge)?;
                let members = old.polroles.trim_matches(['{', '}']).split(',')
                    .filter(|s| *s != source.to_string()).collect::<Vec<_>>();
                if members.is_empty() {
                    roots.insert(ObjectAddress::whole(Policy::DEF.oid, old.oid));
                } else {
                    let mut new = old.clone();
                    new.polroles = format!("{{{}}}", members.join(","));
                    writer.change(Some(&old), Some(&new))?;
                }
            }
            for (object, edge) in owners {
                grants.remove(&object);
                if self.lock_owned_for_drop(tx, &edit, object, edge)? {
                    roots.insert(object);
                }
            }
            for object in grants {
                // RemoveRoleFromObjectACL opens the selected object when it
                // reaches the grant. An earlier deletion lock may have waited
                // while another grantee was added to the same ACL.
                let current = tx.view()?;
                let acl = self.edit(tx, current.as_ref()).with_search_path(path).as_role(actor)?;
                let role = acl.writer().read.require::<Role>(source)?;
                acl.revoke_object_grants(object, &[&role.rolname])?;
            }
            writer.revoke_memberships_by(source)?;
        }
        Ok(roots.into_iter().collect())
    }

    fn lock_owned_for_drop(
        &self, tx: &impl catalog_storage::SchemaChange, edit: &CatalogEdit<'_>, object: ObjectAddress, edge: i64,
    ) -> error::Result<bool> {
        #[derive(Debug, thiserror::Error)]
        #[error("ownership dependency changed")]
        struct ChangedOwner;

        let result = tx.with_savepoint(|| {
            let locked = edit.edit_owner(object, None);
            let stale = matches!(locked, Err(Error::Transaction(error::transaction::Failure::StaleSchema)));
            if !stale {
                locked?;
            }
            // Recheck the selected pg_shdepend tuple, not just the owner ID.
            // Transferring away and back also replaces the original tuple.
            let latest = tx.view()?;
            let version = edit.snapshot.version();
            if latest.version() != version {
                let row = tx.lock_row(SharedDependency::DEF.tablet(GLOBAL), &row_store::key(edge), version)?;
                if !matches!(row, catalog_storage::RowLockResult::Locked) {
                    return Err(ChangedOwner.into());
                }
            }
            if stale {
                // The deletion lock is held. Refresh only this object's descriptor,
                // never the source list or the scan that selected the object.
                self.edit(tx, latest.as_ref()).as_role(edit.actor)?.edit_owner(object, None)?;
            }
            Ok(true)
        });
        match result {
            Err(e) if e.is::<ChangedOwner>() => Ok(false),
            other => other,
        }
    }
}

impl Reader<'_> {
    fn drop_owned_dependencies(
        self, source: Oid,
    ) -> Result<(BTreeMap<ObjectAddress, i64>, BTreeSet<ObjectAddress>, Vec<SharedDependency>), Error> {
        let mut policies = Vec::new();
        let mut owners = BTreeMap::new();
        let mut grants = BTreeSet::new();
        for edge in self.all::<SharedDependency>()? {
            let database = edge.dbid == Oid::INVALID && edge.classid == Database::DEF.oid;
            if (edge.dbid != Oid(self.db.0) && !database)
                || edge.refclassid != Role::DEF.oid || edge.refobjid != source
            {
                continue;
            }
            let object = ObjectAddress::whole(edge.classid, edge.objid);
            match edge.deptype.as_str() {
                "o" if database => {} // DROP OWNED never drops a database.
                "o" => { owners.insert(object, edge._key); }
                "a" => { grants.insert(object); }
                "r" if edge.classid == Policy::DEF.oid => policies.push(edge),
                _ => return Err(Error::InvalidCatalog),
            }
        }
        Ok((owners, grants, policies))
    }
}

impl CatalogEdit<'_> {
    fn edit_owner(&self, object: ObjectAddress, target: Option<Oid>) -> Result<(), Error> {
        let writer = self.writer();
        let read = writer.read;
        let id = object.object_id;
        match object.class_id {
            kind if kind == Policy::DEF.oid && target.is_none() => {}
            kind if kind == Class::DEF.oid => {
                // REASSIGN has already checked privileges for the selected source
                // roles. Open the selected relation by OID, even if it changed owners.
                let before = match target {
                    Some(_) => read.get::<Class>(id)?.ok_or(Error::CannotOpenRelation(id))?,
                    None => read.require::<Class>(id)?,
                };
                let row = self.lock_relation_path(before, AccessExclusive)?;
                if let Some(owner) = target.filter(|&owner| owner != row.relowner) {
                    self.reassign_relation(&row, owner)?;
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
                        self.reassign_relation(&class, owner)?;
                    }
                    return Ok(());
                }
                self.lock_record(&row, ObjectLockKind::Type, AccessExclusive)?;
                if row.typtype == "r" {
                    let multi = read.require::<RangeDefinition>(id)?.rngmultitypid;
                    self.lock_scalar_type(&self.bound_type(multi)?, AccessExclusive)?;
                }
                if let Some(owner) = target {
                    writer.pin_owner(owner)?;
                    writer.transfer_type(id, owner)?;
                }
            }
            kind if kind == Extension::DEF.oid => {
                let old = read.require::<Extension>(id)?;
                self.lock_extension(&old)?;
                if let Some(owner) = target {
                    let mut next = old.clone();
                    next.extowner = owner;
                    writer.change_owned(Some(&old), Some(&next))?;
                }
            }
            kind if kind == LargeObject::DEF.oid => {
                let old = read.require::<LargeObjectMetadata>(id)?;
                writer.lock_catalog_row(LargeObjectMetadata::DEF.tablet(read.db), id)?;
                if let Some(owner) = target {
                    let mut next = old.clone();
                    writer.pin_owner(owner)?;
                    next.lomowner = owner;
                    writer.transfer_acl(&old, &mut next)?;
                    writer.change_owned(Some(&old), Some(&next))?;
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
            kind if kind == DefaultAcl::DEF.oid => {
                if target.is_none() {
                    writer.lock_catalog_row(DefaultAcl::DEF.tablet(read.db), id)?;
                }
            }
            kind if kind == Operator::DEF.oid => {
                let old = self.lock_operator(id, AccessExclusive)?;
                if let Some(owner) = target {
                    writer.pin_owner(owner)?;
                    let new = Operator { oprowner: owner, ..old.clone() };
                    writer.change_owned(Some(&old), Some(&new))?;
                }
            }
            kind if kind == Statistics::DEF.oid => {
                let row = self.lock_statistics(id)?;
                if let Some(owner) = target {
                    let mut next = row.clone();
                    writer.pin_owner(owner)?;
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
                    writer.pin_owner(owner)?;
                    next.pubowner = owner;
                    writer.change_owned(Some(&row), Some(&next))?;
                }
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(())
    }

    pub(super) fn reassign_relation(&self, class: &Class, owner: Oid) -> Result<(), Error> {
        // Column ACLs can change without updating pg_class, and a row type
        // has its own ACL lock. Read the dependent rows after both locks.
        if class.reltype != Oid::INVALID {
            self.lock_scalar_type(&self.bound_type(class.reltype)?, AccessExclusive)?;
        }
        self.writer().pin_owner(owner)?;
        let snapshot = self.tx.view()?;
        let writer = Writer { read: self.catalog.local(snapshot.as_ref()), tx: self.tx };
        writer.transfer_relation(writer.read.require::<Class>(class.oid)?, owner)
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
            writer.pin_owner(owner)?;
            assign(&mut next, owner);
            writer.transfer_acl(&old, &mut next)?;
            writer.change_owned(Some(&old), Some(&next))?;
        }
        Ok(())
    }
}
