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

//! Role membership and catalog ACL checks.

use catalog_types::acl::{
    acldefault, aclmask, Acl, AclMode, ObjectType, ACL_DELETE, ACL_INSERT, ACL_TRUNCATE,
    ACL_UPDATE, ACL_USAGE,
};
use catalog_storage::View;
use std::collections::BTreeSet;

use crate::{
    Attribute, Class, ClusterCatalog, Database, DatabaseCatalog, Error, Membership, Namespace, Oid,
    Result, Role, FIRST,
};

impl crate::Reader<'_> {
    fn memberships_of(self, member: Oid) -> Result<Vec<Membership>> {
        self.children::<Membership>(Oid(2695), member)
    }
}

/// The roles a session user can exercise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleSet {
    pub user: Oid,
    pub superuser: bool,
    /// Roles whose privileges are inherited through `INHERIT` memberships.
    pub inherited: BTreeSet<Oid>,
    /// Roles the user can `SET ROLE` to.
    pub can_set: BTreeSet<Oid>,
    /// Roles the user can grant membership in.
    pub admin: BTreeSet<Oid>,
}

impl RoleSet {
    /// Load the direct and transitive memberships of `user`.
    pub fn load(snapshot: &dyn View, user: Oid) -> Result<Self> {
        let reader = ClusterCatalog.shared(snapshot);
        let role = reader.require::<Role>(user)?;
        let mut set = Self {
            user,
            superuser: role.rolsuper != 0,
            inherited: BTreeSet::new(),
            can_set: BTreeSet::new(),
            admin: BTreeSet::new(),
        };
        for membership in reader.memberships_of(user)? {
            if membership.inherit_option != 0 && role.rolinherit != 0 {
                set.inherited.insert(membership.roleid);
            }
            if membership.set_option != 0 {
                set.can_set.insert(membership.roleid);
            }
            if membership.admin_option != 0 {
                set.admin.insert(membership.roleid);
            }
        }
        // Expand inherited memberships transitively. `seen` prevents cycles.
        let mut queue: Vec<Oid> = set.inherited.iter().copied().collect();
        let mut seen = set.inherited.clone();
        while let Some(role_oid) = queue.pop() {
            let role = reader.require::<Role>(role_oid)?;
            for membership in reader.memberships_of(role_oid)? {
                if membership.inherit_option != 0
                    && role.rolinherit != 0
                    && seen.insert(membership.roleid)
                {
                    set.inherited.insert(membership.roleid);
                    queue.push(membership.roleid);
                }
            }
        }
        Ok(set)
    }

    pub fn has_privs_of(&self, role: Oid) -> bool {
        role == self.user || self.inherited.contains(&role)
    }

    pub fn can_set_role(&self, role: Oid) -> bool {
        self.can_set.contains(&role)
    }

    pub fn is_admin_of(&self, role: Oid) -> bool {
        self.admin.contains(&role)
    }
}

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
mod tests {
    use super::*;
    use crate::races::store;
    use catalog_types::acl::{
        AclItem, ACL_ALL_RIGHTS_DATABASE, ACL_CONNECT, ACL_CREATE_TEMP, ACL_SELECT,
    };
    use engine::Isolation;

    fn role(oid: u32, name: &str, superuser: bool) -> Role {
        Role {
            oid: Oid(oid),
            rolname: name.into(),
            rolsuper: superuser.into(),
            rolcanlogin: 1,
            rolinherit: 1,
            rolcreaterole: 0,
            rolcreatedb: 0,
            rolreplication: 0,
            rolconnlimit: -1,
            rolpassword: None,
            rolvaliduntil: None,
            rolbypassrls: 0,
            rolconfig: None,
        }
    }

    fn membership(
        oid: u32,
        roleid: u32,
        member: u32,
        inherit: bool,
        set: bool,
        admin: bool,
    ) -> Membership {
        Membership {
            oid: Oid(oid),
            roleid: Oid(roleid),
            member: Oid(member),
            grantor: Oid(10),
            admin_option: admin.into(),
            inherit_option: inherit.into(),
            set_option: set.into(),
        }
    }

    #[test]
    fn role_set_loads_direct_and_transitive_memberships() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let writer = crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        };
        writer.insert(&role(20, "alice", false)).unwrap();
        writer.insert(&role(30, "reader", false)).unwrap();
        writer.insert(&role(40, "writer", false)).unwrap();
        writer.insert(&role(50, "admin", false)).unwrap();
        writer
            .insert(&membership(100, 30, 20, true, true, false))
            .unwrap();
        writer
            .insert(&membership(101, 40, 30, true, false, true))
            .unwrap();
        writer
            .insert(&membership(102, 50, 20, false, false, true))
            .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let set = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(set.user, Oid(20));
        assert!(!set.superuser);
        assert_eq!(set.inherited, BTreeSet::from([Oid(30), Oid(40)]));
        assert_eq!(set.can_set, BTreeSet::from([Oid(30)]));
        assert!(set.is_admin_of(Oid(50)));
        assert!(!set.is_admin_of(Oid(40)));
        assert!(set.has_privs_of(Oid(20)));
        assert!(set.has_privs_of(Oid(30)));
        assert!(set.has_privs_of(Oid(40)));
        assert!(!set.has_privs_of(Oid(10)));
    }

    #[test]
    fn class_acl_uses_public_grantee_and_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&role(20, "alice", false))
        .unwrap();
        let db = catalog
            .database(&snapshot, crate::DEFAULT_DATABASE)
            .unwrap();
        crate::Writer {
            read: db.local(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&Class {
            oid: Oid(20000),
            relname: "t".into(),
            relnamespace: Oid(2200),
            reltype: Oid(20001),
            relowner: Oid(10),
            relfilenode: crate::LocalTabletId(1),
            relkind: "r".into(),
            relnatts: 1,
            relhasindex: 0,
            relisshared: 0,
            relpersistence: "p".into(),
            relispartition: 0,
            relhasrules: 0,
            _revision: 1,
            _generation: 0,
            relacl: Some(Acl::from_iter([
                AclItem::new(Oid(0), Oid(10), ACL_SELECT, 0),
                AclItem::new(Oid(20), Oid(10), ACL_UPDATE, 0),
            ])),
        })
        .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let alice = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(
            pg_class_aclmask(
                &db,
                &snapshot,
                Oid(20000),
                &alice,
                ACL_SELECT | ACL_UPDATE | ACL_DELETE
            )
            .unwrap(),
            ACL_SELECT | ACL_UPDATE
        );
        let root = RoleSet::load(&snapshot, Oid(10)).unwrap();
        assert_eq!(
            pg_class_aclmask(
                &db,
                &snapshot,
                Oid(20000),
                &root,
                catalog_types::acl::ACL_ALL_RIGHTS_RELATION
            )
            .unwrap(),
            catalog_types::acl::ACL_ALL_RIGHTS_RELATION
        );
        let superuser = RoleSet {
            user: Oid(99),
            superuser: true,
            ..RoleSet::default()
        };
        assert_eq!(
            pg_class_aclmask(
                &db,
                &snapshot,
                Oid(20000),
                &superuser,
                catalog_types::acl::ACL_ALL_RIGHTS_RELATION
            )
            .unwrap(),
            catalog_types::acl::ACL_ALL_RIGHTS_RELATION
        );
    }

    #[test]
    fn class_acl_falls_back_to_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&role(20, "alice", false))
        .unwrap();
        let db = catalog
            .database(&snapshot, crate::DEFAULT_DATABASE)
            .unwrap();
        crate::Writer {
            read: db.local(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&Class {
            oid: Oid(20000),
            relname: "t".into(),
            relnamespace: Oid(2200),
            reltype: Oid(20001),
            relowner: Oid(10),
            relfilenode: crate::LocalTabletId(1),
            relkind: "r".into(),
            relnatts: 1,
            relhasindex: 0,
            relisshared: 0,
            relpersistence: "p".into(),
            relispartition: 0,
            relhasrules: 0,
            _revision: 1,
            _generation: 0,
            relacl: None,
        })
        .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let alice = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(
            pg_class_aclmask(&db, &snapshot, Oid(20000), &alice, ACL_SELECT).unwrap(),
            0
        );
        let root = RoleSet::load(&snapshot, Oid(10)).unwrap();
        assert_eq!(
            pg_class_aclmask(&db, &snapshot, Oid(20000), &root, ACL_SELECT).unwrap(),
            ACL_SELECT
        );
    }

    #[test]
    fn namespace_acl_uses_explicit_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&role(20, "alice", false))
        .unwrap();
        let db = catalog
            .database(&snapshot, crate::DEFAULT_DATABASE)
            .unwrap();
        crate::Writer {
            read: db.local(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&Namespace {
            oid: Oid(20000),
            nspname: "app".into(),
            nspowner: Oid(10),
            nspacl: Some(Acl::from_iter([AclItem::new(
                Oid(20),
                Oid(10),
                ACL_USAGE,
                0,
            )])),
        })
        .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let alice = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(
            pg_namespace_aclmask(
                &db,
                &snapshot,
                Oid(20000),
                &alice,
                ACL_USAGE | catalog_types::acl::ACL_CREATE
            )
            .unwrap(),
            ACL_USAGE
        );
        let root = RoleSet::load(&snapshot, Oid(10)).unwrap();
        assert_eq!(
            pg_namespace_aclmask(
                &db,
                &snapshot,
                Oid(20000),
                &root,
                catalog_types::acl::ACL_ALL_RIGHTS_SCHEMA
            )
            .unwrap(),
            catalog_types::acl::ACL_ALL_RIGHTS_SCHEMA
        );
    }

    #[test]
    fn database_acl_default_grants_public_connect_and_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&role(20, "alice", false))
        .unwrap();
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&Database {
            oid: Oid(20000),
            datname: "app".into(),
            datdba: Oid(10),
            datallowconn: 1,
            datacl: None,
        })
        .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let alice = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(
            pg_database_aclmask(
                &catalog,
                &snapshot,
                Oid(20000),
                &alice,
                ACL_CONNECT | ACL_CREATE_TEMP | catalog_types::acl::ACL_CREATE
            )
            .unwrap(),
            ACL_CONNECT | ACL_CREATE_TEMP
        );
        let root = RoleSet::load(&snapshot, Oid(10)).unwrap();
        assert_eq!(
            pg_database_aclmask(
                &catalog,
                &snapshot,
                Oid(20000),
                &root,
                ACL_ALL_RIGHTS_DATABASE
            )
            .unwrap(),
            ACL_ALL_RIGHTS_DATABASE
        );
    }

    #[test]
    fn attribute_acl_returns_zero_for_null() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        crate::Writer {
            read: catalog.shared(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        }
        .insert(&role(20, "alice", false))
        .unwrap();
        let db = catalog
            .database(&snapshot, crate::DEFAULT_DATABASE)
            .unwrap();
        let writer = crate::Writer {
            read: db.local(&snapshot),
            tx: &engine.catalog_transaction(&tx),
        };
        writer
            .insert(&Class {
                oid: Oid(20000),
                relname: "t".into(),
                relnamespace: Oid(2200),
                reltype: Oid(20001),
                relowner: Oid(10),
                relfilenode: crate::LocalTabletId(1),
                relkind: "r".into(),
                relnatts: 1,
                relhasindex: 0,
                relisshared: 0,
                relpersistence: "p".into(),
                relispartition: 0,
                relhasrules: 0,
                _revision: 1,
                _generation: 0,
                relacl: None,
            })
            .unwrap();
        writer
            .insert(&Attribute {
                _key: (i64::from(Oid(20000)) << 16) | 1,
                attrelid: Oid(20000),
                attname: "c".into(),
                atttypid: Oid(23),
                attnum: 1,
                attnotnull: 0,
                atthasdef: 0,
                attisdropped: 0,
                atttypmod: -1,
                attcollation: Oid::INVALID,
                _id: 16,
                _kind: 4,
                _key_position: 0,
                _added: 0,
                _dropped: 0,
                _size: 4,
                _precision: 0,
                _scale: 0,
                _missing: Vec::new(),
                _has_missing: 0,
                attacl: None,
            })
            .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let alice = RoleSet::load(&snapshot, Oid(20)).unwrap();
        assert_eq!(
            pg_attribute_aclmask(&db, &snapshot, Oid(20000), 1, &alice, ACL_SELECT).unwrap(),
            0
        );
        let root = RoleSet::load(&snapshot, Oid(10)).unwrap();
        assert_eq!(
            pg_attribute_aclmask(&db, &snapshot, Oid(20000), 1, &root, ACL_SELECT).unwrap(),
            ACL_SELECT
        );
    }

    #[test]
    fn acl_check_allows_owner_and_denies_others() {
        let alice = RoleSet {
            user: Oid(10),
            ..RoleSet::default()
        };
        aclcheck(ObjectType::Table, Oid(10), None, ACL_SELECT, &alice).unwrap();
        let nobody = RoleSet {
            user: Oid(99),
            ..RoleSet::default()
        };
        assert!(matches!(
            aclcheck(ObjectType::Table, Oid(10), None, ACL_SELECT, &nobody),
            Err(Error::InsufficientPrivilege)
        ));
    }
}
