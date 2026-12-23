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

//! Database grants are shared, schema grants belong to one database.
//! Both use the caller's snapshot, including writes from earlier commands.

use super::*;
use catalog_storage::{ObjectLockKind, ObjectLockMode};

impl Reader<'_> {
    pub(crate) fn has_acl(
        self,
        object: &impl AclRecord,
        actor: Oid,
        rights: Privileges,
        options: Privileges,
    ) -> Result<bool, Error> {
        let role = if actor == Oid::INVALID {
            None
        } else {
            self.get::<Role>(actor)?
        };
        if role.as_ref().is_some_and(|r| r.rolsuper != 0) {
            return Ok(true);
        }
        let roles = if role.is_some() {
            self.inherited_roles(actor)?
        } else {
            Vec::new()
        };
        if roles.contains(&object.acl_owner()) && (!options.is_empty() || object.acl().is_none()) {
            return Ok(true);
        }
        if object.kind()? == AclKind::LargeObject
            && ((rights.contains(Privileges::SELECT) && roles.contains(&Role::READ_ALL_DATA))
                || (rights.contains(Privileges::UPDATE) && roles.contains(&Role::WRITE_ALL_DATA)))
        {
            return Ok(true);
        }
        if object.kind()? == AclKind::Schema
            && rights.contains(Privileges::USAGE)
            && (roles.contains(&Role::READ_ALL_DATA) || roles.contains(&Role::WRITE_ALL_DATA))
        {
            return Ok(true);
        }
        if object.acl().is_none() {
            return Ok(!object.public_rights()?.intersection(rights).is_empty());
        }
        for item in Acl::load(self, object)?.items {
            if (!item.rights.intersection(rights).is_empty()
                || !item.options.intersection(options).is_empty())
                && (item.grantee.is_empty() || roles.contains(&self.role_id(&item.grantee)?))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn require_database(self, actor: Oid, mode: Privileges) -> Result<(), Error> {
        if actor == role::SUPERUSER {
            return Ok(());
        }
        let db = self.require::<Database>(Oid(self.db.0))?;
        if !self.has_acl(&db, actor, mode, Privileges::default())? {
            return Err(Error::RelationPermission("database", db.datname));
        }
        Ok(())
    }

    pub(crate) fn schema_access(
        self,
        actor: Oid,
        ns: Oid,
        mode: Privileges,
    ) -> Result<bool, Error> {
        if actor == role::SUPERUSER {
            return Ok(true);
        }
        let schema = self.require::<Namespace>(ns)?;
        if temporary_schema(&schema.nspname) {
            return Ok(true);
        }
        self.has_acl(&schema, actor, mode, Privileges::default())
    }

    pub(crate) fn acl_object(self, kind: AclKind, name: &str) -> Result<Oid, Error> {
        match kind {
            AclKind::LargeObject => {
                let oid = Oid(name.parse().map_err(|_| Error::InvalidCatalog)?);
                self.get::<LargeObjectMetadata>(oid)?.map(|row| row.oid)
                    .ok_or(Error::MissingLargeObject(oid.0))
            }
            AclKind::Language => self
                .lookup::<Language>(Oid(2681), name.as_bytes())?
                .map(|row| row.oid)
                .ok_or_else(|| Error::MissingMember("language", name.into())),
            AclKind::Database => self
                .lookup::<Database>(Oid(2671), name.as_bytes())?
                .map(|db| db.oid)
                .ok_or_else(|| Error::MissingMember("database", name.into())),
            AclKind::Schema => self
                .namespace(name)?
                .ok_or_else(|| Error::MissingMember("schema", name.into())),
            _ => Err(Error::InvalidCatalog),
        }
    }
}

impl CatalogEdit<'_> {
    pub fn change_function_privileges(
        &self, kind: &'static str, ids: &[Oid], grantees: &[&str], modes: Option<Privileges>, change: PrivilegeChange,
    ) -> Result<Vec<String>, Error> {
        let rights = modes.unwrap_or(Privileges::EXECUTE);
        AclKind::validate_for(kind, Privileges::EXECUTE, rights)?;
        let read = self.writer().read;
        let mut warnings = Vec::new();
        for &name in grantees {
            if !name.is_empty() {
                read.role_id(name)?;
            }
        }
        // A list can name one overload more than once. Both explicit lists
        // and schema grants acquire procedure locks in the same order.
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            let row = read.require::<Proc>(id)?;
            self.lock_record(&row, ObjectLockKind::Procedure, ObjectLockMode::ShareRowExclusive)?;
            if self.apply_privileges(&row, grantees, rights, change)? {
                continue;
            }
            if !read.has_acl(&row, self.actor, Privileges::EXECUTE, Privileges::default())? {
                return Err(Error::RelationPermission("function", row.proname));
            }
            warnings.push(row.proname);
        }
        Ok(warnings)
    }

    pub fn change_type_privileges(
        &self, ids: &[Oid], domain: bool, grantees: &[&str],
        modes: Option<Privileges>, change: PrivilegeChange,
    ) -> Result<Vec<String>, Error> {
        let mut warnings = Vec::new();
        let rights = modes.unwrap_or_else(|| AclKind::Type.modes());
        AclKind::Type.validate(rights)?;
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            let row = self.bound_type(id)?;
            if domain && row.typtype != "d" {
                return Err(Error::NotDomain(row.typname));
            }
            if row.typelem != Oid::INVALID {
                return Err(Error::ArrayPrivilege);
            }
            if row.typtype == "m" {
                return Err(Error::MultirangePrivilege);
            }
            if id < Oid(crate::FIRST) {
                return Err(Error::UnsupportedConstraint);
            }
            self.lock_scalar_type(&row, ObjectLockMode::ShareRowExclusive)?;
            if !self.apply_privileges(&row, grantees, rights, change)? {
                if !self.writer().read.has_acl(&row, self.actor, Privileges::USAGE, Default::default())? {
                    return Err(Error::RelationPermission("type", row.typname));
                }
                warnings.push(row.typname);
            }
        }
        Ok(warnings)
    }

    pub fn change_scope_privileges(
        &self,
        kind: AclKind,
        names: &[&str],
        grantees: &[&str],
        modes: Option<Privileges>,
        change: PrivilegeChange,
    ) -> Result<Vec<String>, Error> {
        let mut warnings = Vec::new();
        let rights = modes.unwrap_or_else(|| kind.modes());
        kind.validate(rights)?;
        let r = self.writer().read;
        let ids = names
            .iter()
            .map(|name| r.acl_object(kind, name))
            .collect::<Result<BTreeSet<_>, _>>()?;
        for id in ids {
            let (allowed, name) = match kind {
                AclKind::Language => {
                    let row = r.require::<Language>(id)?;
                    if row.lanpltrusted == 0 {
                        return Err(Error::UntrustedLanguage(row.lanname));
                    }
                    let applied = self.apply_privileges(&row, grantees, rights, change)?;
                    if !applied && r.has_acl(&row, self.actor, Privileges::USAGE, Privileges::default())? {
                        warnings.push(row.lanname);
                        continue;
                    }
                    (applied, row.lanname)
                }
                AclKind::LargeObject => {
                    let row = r.require::<LargeObjectMetadata>(id)?;
                    (self.apply_privileges(&row, grantees, rights, change)?, id.0.to_string())
                }
                AclKind::Database => {
                    let db = r.require::<Database>(id)?;
                    (
                        self.apply_privileges(&db, grantees, rights, change)?,
                        db.datname,
                    )
                }
                AclKind::Schema => {
                    let ns = r.require::<Namespace>(id)?;
                    self.lock_record(
                        &ns,
                        ObjectLockKind::Namespace,
                        ObjectLockMode::ShareRowExclusive,
                    )?;
                    (
                        self.apply_privileges(&ns, grantees, rights, change)?,
                        ns.nspname,
                    )
                }
                _ => return Err(Error::InvalidCatalog),
            };
            if !allowed {
                return Err(Error::RelationPermission(kind.name(), name));
            }
        }
        Ok(warnings)
    }

    pub(in crate::edit) fn revoke_object_grants(
        &self,
        object: ObjectAddress,
        roles: &[&str],
    ) -> Result<(), Error> {
        let w = self.writer();
        let id = object.object_id;
        let revoke = PrivilegeChange::Revoke {
            grantor: None,
            option_only: false,
            cascade: true,
        };
        match object.class_id {
            kind if kind == Class::DEF.oid => {
                let row = self.lock_resolved(
                    w.read.require::<Class>(id)?,
                    ObjectLockMode::AccessExclusive,
                    None,
                )?;
                self.edit_relation_grants(&row, roles, row.all_privileges(), &[], revoke, GrantScope::DropOwned)?;
            }
            kind if kind == Database::DEF.oid => {
                let db = w.read.require::<Database>(id)?;
                self.apply_privileges(&db, roles, Privileges::DATABASE, revoke)?;
            }
            kind if kind == Language::DEF.oid => {
                self.apply_privileges(&w.read.require::<Language>(id)?, roles, Privileges::USAGE, revoke)?;
            }
            kind if kind == LargeObject::DEF.oid => {
                let row = w.read.require::<LargeObjectMetadata>(id)?;
                self.apply_privileges(&row, roles, AclKind::LargeObject.modes(), revoke)?;
            }
            kind if kind == DefaultAcl::DEF.oid => {
                w.revoke_default(&w.read.require::<DefaultAcl>(id)?, roles)?
            }
            kind if kind == Namespace::DEF.oid => {
                self.revoke_record::<Namespace>(id, ObjectLockKind::Namespace, roles, revoke)?
            }
            kind if kind == Proc::DEF.oid => {
                self.revoke_record::<Proc>(id, ObjectLockKind::Procedure, roles, revoke)?
            }
            kind if kind == TypeDefinition::DEF.oid => {
                self.revoke_record::<TypeDefinition>(id, ObjectLockKind::Type, roles, revoke)?
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(())
    }

    fn revoke_record<T: AclRecord>(
        &self,
        id: Oid,
        kind: ObjectLockKind,
        roles: &[&str],
        change: PrivilegeChange,
    ) -> Result<(), Error> {
        let row = self.writer().read.require::<T>(id)?;
        // Protect the object from deletion. Like a normal grant, serialize
        // the actual ACL update on the catalog tuple, not the object lock.
        self.lock_record(&row, kind, ObjectLockMode::RowShare)?;
        self.apply_privileges(&row, roles, row.kind()?.modes(), change)?;
        Ok(())
    }
}
