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
use catalog_types::acl::{ACL_ALL_RIGHTS_RELATION, ACL_CONNECT, ACL_SELECT, ACL_USAGE, AclItem};
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use engine::Isolation;

/// Stage a one-column table in `public` through the regular DDL path.
fn stage_table(
    engine: &engine::StorageEngine,
    catalog: &DatabaseCatalog<'_>,
    tx: &engine::Transaction,
    name: TableName<'_>,
) {
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let schema = VersionedColumns::initial(vec![ColumnDefinition::for_create(
        16,
        b"id".to_vec(),
        ColumnKind::Signed(sql_types::IntegerWidth::I32),
        4,
        1,
        false,
    )]);
    let changes = engine.catalog_transaction(tx);
    let edit = catalog.edit(&changes, &snapshot);
    let roots = edit.new_tablets(1).unwrap();
    engine.stage_roots(tx, &roots).unwrap();
    let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
    engine.stage_layout(tx, roots[0], Some(&layout)).unwrap();
    edit.stage_create_table(name, (&schema).into(), &roots)
        .unwrap();
}

/// Read back a table's class row after the transaction commits.
fn class_row(storage: &engine::StorageEngine, name: TableName<'_>) -> Class {
    let catalog = ClusterCatalog;
    let snapshot = storage.snapshot(None).unwrap();
    let reader = catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot);
    let namespace = reader.namespace(name.schema).unwrap().unwrap();
    reader.class(name.table, namespace).unwrap().unwrap()
}

#[test]
fn grant_database_persists_in_the_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let changes = engine.catalog_transaction(&tx);
    let edit = catalog.edit(&changes, &snapshot);
    let alice = edit
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    edit.grant_database("test", AclItem::new(alice, Oid(10), ACL_CONNECT, 0))
        .unwrap();
    engine.commit(&tx).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    let reader = catalog.shared(&snapshot);
    let database = reader
        .lookup::<Database>(Oid(2671), b"test")
        .unwrap()
        .unwrap();
    assert_eq!(
        database.datacl,
        Some(Acl::from_iter([
            AclItem::new(
                Oid(0),
                Oid(10),
                catalog_types::acl::ACL_CREATE_TEMP | ACL_CONNECT,
                0,
            ),
            AclItem::new(
                Oid(10),
                Oid(10),
                catalog_types::acl::ACL_ALL_RIGHTS_DATABASE,
                0
            ),
            AclItem::new(alice, Oid(10), ACL_CONNECT, 0),
        ]))
    );
}

#[test]
fn grant_schema_persists_in_the_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let alice = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_schema("app", false)
        .unwrap();
    // Reads inside the transaction need its own snapshot.
    let view = engine.catalog_snapshot(&tx).unwrap();
    let schema = db.local(&view).namespace("app").unwrap().unwrap();
    // A fresh schema has no ACL: the default applies.
    assert_eq!(
        db.local(&view).require::<Namespace>(schema).unwrap().nspacl,
        None
    );
    // System schemas are seed-verified, so they are not editable yet.
    assert!(matches!(
        db.edit(&engine.catalog_transaction(&tx), &snapshot)
            .grant_schema("public", AclItem::new(alice, Oid(10), ACL_USAGE, 0)),
        Err(Error::ProtectedCatalog)
    ));
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_schema("app", AclItem::new(alice, Oid(10), ACL_USAGE, 0))
        .unwrap();
    engine.commit(&tx).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    let namespace = catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot)
        .require::<Namespace>(schema)
        .unwrap();
    // Unlike the system schemas, a user schema starts without PUBLIC.
    assert_eq!(
        namespace.nspacl,
        Some(Acl::from_iter([
            AclItem::new(
                Oid(10),
                Oid(10),
                catalog_types::acl::ACL_ALL_RIGHTS_SCHEMA,
                0
            ),
            AclItem::new(alice, Oid(10), ACL_USAGE, 0),
        ]))
    );
}

#[test]
fn default_acl_inserts_then_merges() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let alice = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let db = catalog
        .database(&snapshot, crate::DEFAULT_DATABASE)
        .unwrap();
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &snapshot);
    edit.set_default_acl(
        Oid(10),
        Oid(0),
        'r',
        AclItem::new(alice, Oid(10), ACL_USAGE, 0),
        AclModeChg::Add,
    )
    .unwrap();
    edit.set_default_acl(
        Oid(10),
        Oid(0),
        'r',
        AclItem::new(alice, Oid(10), ACL_CONNECT, 0),
        AclModeChg::Add,
    )
    .unwrap();
    engine.commit(&tx).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    let row = catalog
        .database(&snapshot, crate::DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot)
        .default_acl(Oid(10), Oid(0), 'r')
        .unwrap()
        .expect("default ACL row");
    assert_eq!(
        row.defaclacl,
        Acl::from_iter([AclItem::new(alice, Oid(10), ACL_USAGE | ACL_CONNECT, 0)])
    );
}

#[test]
fn table_revoke_restricted_refuses_while_downstream_grants_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let alice = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let bob = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("bob", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    let table = TableName {
        schema: "public",
        table: "t",
    };
    stage_table(&engine, &db, &tx, table);
    // Root lets alice pass SELECT on; alice passes it to bob.
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_table(table, AclItem::new(alice, Oid(10), ACL_SELECT, ACL_SELECT))
        .unwrap();
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_table(table, AclItem::new(bob, alice, ACL_SELECT, 0))
        .unwrap();
    // PostgreSQL refuses to abandon bob's privilege without CASCADE.
    assert!(matches!(
        db.edit(&engine.catalog_transaction(&tx), &snapshot)
            .revoke_table(
                table,
                AclItem::new(alice, Oid(10), ACL_SELECT, ACL_SELECT),
                AclDropBehavior::Restrict,
            ),
        Err(Error::DependentPrivileges)
    ));
    // Revoking only the privilege, not the option, is fine.
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .revoke_table(
            table,
            AclItem::new(alice, Oid(10), ACL_SELECT, 0),
            AclDropBehavior::Restrict,
        )
        .unwrap();
    engine.commit(&tx).unwrap();

    assert_eq!(
        class_row(&engine, table).relacl,
        Some(Acl::from_iter([
            AclItem::new(Oid(10), Oid(10), ACL_ALL_RIGHTS_RELATION, 0),
            AclItem::new(alice, Oid(10), 0, ACL_SELECT),
            AclItem::new(bob, alice, ACL_SELECT, 0),
        ]))
    );
}

#[test]
fn table_revoke_cascade_drops_downstream_grants() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let alice = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let bob = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("bob", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    let table = TableName {
        schema: "public",
        table: "t",
    };
    stage_table(&engine, &db, &tx, table);
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_table(table, AclItem::new(alice, Oid(10), ACL_SELECT, ACL_SELECT))
        .unwrap();
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_table(table, AclItem::new(bob, alice, ACL_SELECT, 0))
        .unwrap();
    // A cascading revoke also removes what alice granted onward.
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .revoke_table(
            table,
            AclItem::new(alice, Oid(10), ACL_SELECT, ACL_SELECT),
            AclDropBehavior::Cascade,
        )
        .unwrap();
    engine.commit(&tx).unwrap();

    assert_eq!(
        class_row(&engine, table).relacl,
        Some(Acl::from_iter([AclItem::new(
            Oid(10),
            Oid(10),
            ACL_ALL_RIGHTS_RELATION,
            0
        )]))
    );
}

#[test]
fn column_grant_then_revoke_updates_attacl() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let alice = catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_role("alice", Oid(10), crate::RoleOptions::default())
        .unwrap();
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    let table = TableName {
        schema: "public",
        table: "t",
    };
    stage_table(&engine, &db, &tx, table);
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_column(table, "id", AclItem::new(alice, Oid(10), ACL_SELECT, 0))
        .unwrap();
    engine.commit(&tx).unwrap();

    let column_acl = |storage: &engine::StorageEngine| {
        let snapshot = storage.snapshot(None).unwrap();
        let reader = ClusterCatalog
            .database(&snapshot, DEFAULT_DATABASE)
            .unwrap()
            .local(&snapshot);
        reader
            .attributes(class_row(storage, table).oid)
            .unwrap()
            .remove(0)
            .attacl
    };
    assert_eq!(
        column_acl(&engine),
        Some(Acl::from_iter([AclItem::new(
            alice,
            Oid(10),
            ACL_SELECT,
            0
        )]))
    );

    // Revoking the only privilege drops the item; an empty ACL is NULL.
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .revoke_column(
            table,
            "id",
            AclItem::new(alice, Oid(10), ACL_SELECT, 0),
            AclDropBehavior::Restrict,
        )
        .unwrap();
    engine.commit(&tx).unwrap();
    assert_eq!(column_acl(&engine), None);
}

#[test]
fn grant_to_an_undefined_role_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    assert!(matches!(
        catalog
            .edit(&engine.catalog_transaction(&tx), &snapshot)
            .grant_database("test", AclItem::new(Oid(20), Oid(10), ACL_CONNECT, 0)),
        Err(Error::UndefinedRole)
    ));
    engine.abort(&tx).unwrap();
}

#[test]
fn column_grant_on_missing_column_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    let table = TableName {
        schema: "public",
        table: "t",
    };
    stage_table(&engine, &db, &tx, table);
    assert!(matches!(
        db.edit(&engine.catalog_transaction(&tx), &snapshot)
            .grant_column(table, "missing", AclItem::new(Oid(20), Oid(10), 0, 0)),
        Err(Error::AttributeNotFound)
    ));
    engine.abort(&tx).unwrap();
}

#[test]
fn schema_grant_then_revoke_public_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .create_schema("app", false)
        .unwrap();
    let schema = db
        .local(&engine.catalog_snapshot(&tx).unwrap())
        .namespace("app")
        .unwrap()
        .unwrap();
    db.edit(&engine.catalog_transaction(&tx), &snapshot)
        .grant_schema("app", AclItem::new(Oid(0), Oid(10), ACL_USAGE, 0))
        .unwrap();
    engine.commit(&tx).unwrap();

    let acl = |engine: &engine::StorageEngine| {
        let snapshot = engine.snapshot(None).unwrap();
        ClusterCatalog
            .database(&snapshot, DEFAULT_DATABASE)
            .unwrap()
            .local(&snapshot)
            .require::<Namespace>(schema)
            .unwrap()
            .nspacl
    };
    // With PUBLIC admitted the ACL is {=U/root, root=UC/root}.
    assert_eq!(
        acl(&engine),
        Some(Acl::from_iter([
            AclItem::new(Oid(0), Oid(10), ACL_USAGE, 0),
            AclItem::new(
                Oid(10),
                Oid(10),
                catalog_types::acl::ACL_ALL_RIGHTS_SCHEMA,
                0
            ),
        ]))
    );

    // Taking PUBLIC's USAGE back leaves the owner alone.
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        .revoke_schema(
            "app",
            AclItem::new(Oid(0), Oid(10), ACL_USAGE, 0),
            AclDropBehavior::Restrict,
        )
        .unwrap();
    engine.commit(&tx).unwrap();

    assert_eq!(
        acl(&engine),
        Some(Acl::from_iter([AclItem::new(
            Oid(10),
            Oid(10),
            catalog_types::acl::ACL_ALL_RIGHTS_SCHEMA,
            0
        )]))
    );
}

#[test]
fn revoke_database_removes_public_from_the_default_acl() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = store(tmp.path());
    let snapshot = engine.snapshot(None).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let catalog = ClusterCatalog;
    catalog
        .edit(&engine.catalog_transaction(&tx), &snapshot)
        // The default is {=Tc/owner, owner=CTc/owner}; drop PUBLIC's.
        .revoke_database(
            "test",
            AclItem::new(
                Oid(0),
                Oid(10),
                catalog_types::acl::ACL_CREATE_TEMP | ACL_CONNECT,
                0,
            ),
            AclDropBehavior::Restrict,
        )
        .unwrap();
    engine.commit(&tx).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    let database = catalog
        .shared(&snapshot)
        .lookup::<Database>(Oid(2671), b"test")
        .unwrap()
        .unwrap();
    assert_eq!(
        database.datacl,
        Some(Acl::from_iter([AclItem::new(
            Oid(10),
            Oid(10),
            catalog_types::acl::ACL_ALL_RIGHTS_DATABASE,
            0
        )]))
    );
}
