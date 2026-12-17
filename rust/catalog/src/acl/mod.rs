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

//! Catalog ACL checks: the privilege masks of each object kind and `aclcheck`.

use catalog_storage::View;
use catalog_types::acl::{
    ACL_DELETE, ACL_INSERT, ACL_TRUNCATE, ACL_UPDATE, ACL_USAGE, Acl, AclMode, ObjectType,
    acldefault, aclmask,
};

use crate::{
    Attribute, Class, ClusterCatalog, Database, DatabaseCatalog, Error, FIRST, Namespace, Oid,
    Result,
};

mod role_set;

pub use role_set::RoleSet;

/// Privileges held by `roles` on a relation.
pub fn pg_class_aclmask(
    catalog: &DatabaseCatalog<'_>,
    snapshot: &dyn View,
    oid: Oid,
    roles: &RoleSet,
    mask: AclMode,
) -> Result<AclMode> {
    let reader = catalog.local(snapshot);
    let class = reader.require::<Class>(oid)?;
    if roles.superuser {
        return Ok(mask);
    }
    let mut mask = mask;
    // Only a superuser may modify a system catalog.
    if class.oid.0 < FIRST
        && (mask & (ACL_INSERT | ACL_UPDATE | ACL_DELETE | ACL_TRUNCATE | ACL_USAGE)) != 0
    {
        mask &= !(ACL_INSERT | ACL_UPDATE | ACL_DELETE | ACL_TRUNCATE | ACL_USAGE);
    }
    let owner = class.relowner;
    if roles.has_privs_of(owner) {
        return Ok(mask);
    }
    let objtype = if class.relkind == "S" {
        ObjectType::Sequence
    } else {
        ObjectType::Table
    };
    let default_acl;
    let acl = match class.relacl.as_ref() {
        Some(acl) => acl,
        None => {
            default_acl = acldefault(objtype, owner);
            &default_acl
        }
    };
    Ok(aclmask(acl, roles.user, owner, mask, &|role| {
        roles.has_privs_of(role)
    }))
}

/// Privileges held by `roles` on a schema.
pub fn pg_namespace_aclmask(
    catalog: &DatabaseCatalog<'_>,
    snapshot: &dyn View,
    oid: Oid,
    roles: &RoleSet,
    mask: AclMode,
) -> Result<AclMode> {
    let reader = catalog.local(snapshot);
    let namespace = reader.require::<Namespace>(oid)?;
    if roles.superuser || roles.has_privs_of(namespace.nspowner) {
        return Ok(mask);
    }
    let default_acl;
    let acl = match namespace.nspacl.as_ref() {
        Some(acl) => acl,
        None => {
            default_acl = acldefault(ObjectType::Schema, namespace.nspowner);
            &default_acl
        }
    };
    Ok(aclmask(
        acl,
        roles.user,
        namespace.nspowner,
        mask,
        &|role| roles.has_privs_of(role),
    ))
}

/// Privileges held by `roles` on a database.
pub fn pg_database_aclmask(
    catalog: &ClusterCatalog,
    snapshot: &dyn View,
    oid: Oid,
    roles: &RoleSet,
    mask: AclMode,
) -> Result<AclMode> {
    let reader = catalog.shared(snapshot);
    let database = reader.require::<Database>(oid)?;
    if roles.superuser || roles.has_privs_of(database.datdba) {
        return Ok(mask);
    }
    let default_acl;
    let acl = match database.datacl.as_ref() {
        Some(acl) => acl,
        None => {
            default_acl = acldefault(ObjectType::Database, database.datdba);
            &default_acl
        }
    };
    Ok(aclmask(acl, roles.user, database.datdba, mask, &|role| {
        roles.has_privs_of(role)
    }))
}

/// Column-level privileges. A null `attacl` returns zero, so the caller can
/// fall back to the table-level ACL.
pub fn pg_attribute_aclmask(
    catalog: &DatabaseCatalog<'_>,
    snapshot: &dyn View,
    relation: Oid,
    attnum: i64,
    roles: &RoleSet,
    mask: AclMode,
) -> Result<AclMode> {
    let reader = catalog.local(snapshot);
    let attribute = reader.require::<Attribute>((i64::from(relation) << 16) | attnum)?;
    if roles.superuser {
        return Ok(mask);
    }
    let owner = reader.require::<Class>(relation)?.relowner;
    if roles.has_privs_of(owner) {
        return Ok(mask);
    }
    match attribute.attacl.as_ref() {
        Some(acl) => Ok(aclmask(acl, roles.user, owner, mask, &|role| {
            roles.has_privs_of(role)
        })),
        None => Ok(0),
    }
}

/// Check one privilege mode against an object ACL.
pub fn aclcheck(
    objtype: ObjectType,
    owner: Oid,
    acl: Option<&Acl>,
    mode: AclMode,
    roles: &RoleSet,
) -> Result<()> {
    if roles.superuser || roles.has_privs_of(owner) {
        return Ok(());
    }
    let default_acl;
    let acl = match acl {
        Some(acl) => acl,
        None => {
            default_acl = acldefault(objtype, owner);
            &default_acl
        }
    };
    if aclmask(acl, roles.user, owner, mode, &|role| {
        roles.has_privs_of(role)
    }) & mode
        == mode
    {
        Ok(())
    } else {
        Err(Error::InsufficientPrivilege)
    }
}

#[cfg(test)]
mod tests;
