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

use super::*;
use crate::races::store;
use crate::{Membership, Role};
use catalog_types::acl::{
    ACL_ALL_RIGHTS_DATABASE, ACL_CONNECT, ACL_CREATE_TEMP, ACL_SELECT, AclItem,
};
use engine::Isolation;
use std::collections::BTreeSet;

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
