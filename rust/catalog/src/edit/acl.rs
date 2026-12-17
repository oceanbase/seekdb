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

//! ACL mutations on catalog objects.

use super::*;
use crate::Result;
use crate::RoleSet;
use catalog_types::acl::{
    ACL_ID_PUBLIC, Acl, AclDropBehavior, AclItem, AclModeChg, ObjectType, acldefault, aclupdate,
};

impl crate::Reader<'_> {
    pub(crate) fn default_acl(
        self,
        role: Oid,
        namespace: Oid,
        objtype: char,
    ) -> Result<Option<DefaultAcl>> {
        let key = crate::records::default_acl_key(role, namespace, objtype);
        self.lookup::<DefaultAcl>(Oid(827), &key)
    }
}

/// One privilege change applied to a single ACL.
#[derive(Clone, Copy)]
struct AclChange {
    item: AclItem,
    modechg: AclModeChg,
    behavior: AclDropBehavior,
}

impl AclChange {
    const fn grant(item: AclItem) -> Self {
        Self {
            item,
            modechg: AclModeChg::Add,
            behavior: AclDropBehavior::Restrict,
        }
    }

    const fn revoke(item: AclItem, behavior: AclDropBehavior) -> Self {
        Self {
            item,
            modechg: AclModeChg::Del,
            behavior,
        }
    }

    /// Apply the change the way PostgreSQL's `GRANT`/`REVOKE` does.
    ///
    /// A revoke that drops a grant option refuses under `Restrict` and
    /// recurses under `Cascade`; `has_privs` says what the grantee still
    /// holds through a membership, which is never abandoned.
    fn apply(self, old: &Acl, owner: Oid, has_privs: &dyn Fn(Oid) -> bool) -> Result<Acl> {
        aclupdate(
            old,
            self.item,
            self.modechg,
            owner,
            self.behavior,
            has_privs,
        )
        .map_err(|_| Error::DependentPrivileges)
    }

    /// Apply the change to a stored ACL, starting from the owner's default
    /// while the column is still null.
    ///
    /// A null column means "the default ACL", so an empty result goes back to
    /// null rather than being stored as `{}`.
    fn apply_stored(
        self,
        acl: Option<&Acl>,
        object_type: ObjectType,
        owner: Oid,
        has_privs: &dyn Fn(Oid) -> bool,
    ) -> Result<Option<Acl>> {
        let new = match acl {
            Some(acl) => self.apply(acl, owner, has_privs)?,
            None => self.apply(&acldefault(object_type, owner), owner, has_privs)?,
        };
        Ok(if new.is_empty() { None } else { Some(new) })
    }
}

/// The grantee's role set, for the "does it still hold this grant option
/// through another grantor or membership" test during a revoke.
/// PUBLIC is never a member of anything.
fn grantee_roles(tx: &dyn Edit, grantee: Oid) -> Result<RoleSet> {
    if grantee == ACL_ID_PUBLIC {
        return Ok(RoleSet::default());
    }
    let view = tx.view()?;
    if ClusterCatalog.shared(&*view).get::<Role>(grantee)?.is_none() {
        return Err(Error::UndefinedRole);
    }
    RoleSet::load(&*view, grantee)
}

impl CatalogEdit<'_> {
    /// Grant privileges on a table. `item.grantor` is the role recorded as
    /// the grantor, normally the current role.
    pub fn grant_table(&self, name: TableName<'_>, item: AclItem) -> Result<()> {
        self.change_table_acl(name, AclChange::grant(item))
    }

    /// Revoke privileges on a table. A cascading revoke also drops the
    /// privileges `item.grantee` granted to others on this table.
    pub fn revoke_table(
        &self,
        name: TableName<'_>,
        item: AclItem,
        behavior: AclDropBehavior,
    ) -> Result<()> {
        self.change_table_acl(name, AclChange::revoke(item, behavior))
    }

    fn change_table_acl(&self, name: TableName<'_>, change: AclChange) -> Result<()> {
        let class = self.lock_class_for_acl(name)?;
        let roles = grantee_roles(self.tx, change.item.grantee)?;
        let acl = change.apply_stored(
            class.relacl.as_ref(),
            ObjectType::Table,
            class.relowner,
            &|oid| roles.has_privs_of(oid),
        )?;
        let mut after = class.clone();
        after.relacl = acl;
        self.write_class(&class, after)
    }

    /// Grant privileges on one column. Column privileges add to the table's
    /// privileges; they never restrict them.
    pub fn grant_column(&self, table: TableName<'_>, column: &str, item: AclItem) -> Result<()> {
        self.change_column_acl(table, column, AclChange::grant(item))
    }

    /// Revoke privileges on one column.
    pub fn revoke_column(
        &self,
        table: TableName<'_>,
        column: &str,
        item: AclItem,
        behavior: AclDropBehavior,
    ) -> Result<()> {
        self.change_column_acl(table, column, AclChange::revoke(item, behavior))
    }

    fn change_column_acl(
        &self,
        table: TableName<'_>,
        column: &str,
        change: AclChange,
    ) -> Result<()> {
        let class = self.lock_class_for_acl(table)?;
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.local(&*view),
            tx: self.tx,
        };
        let attribute = writer
            .read
            .attributes(class.oid)?
            .into_iter()
            .find(|attribute| attribute.attname == column)
            .ok_or(Error::AttributeNotFound)?;
        let roles = grantee_roles(self.tx, change.item.grantee)?;
        let acl = change.apply_stored(
            attribute.attacl.as_ref(),
            ObjectType::Column,
            class.relowner,
            &|oid| roles.has_privs_of(oid),
        )?;
        let mut updated = attribute.clone();
        updated.attacl = acl;
        writer.change(Some(&attribute), Some(&updated))
    }

    /// Grant privileges on a schema.
    pub fn grant_schema(&self, name: &str, item: AclItem) -> Result<()> {
        self.change_schema_acl(name, AclChange::grant(item))
    }

    /// Revoke privileges on a schema.
    pub fn revoke_schema(
        &self,
        name: &str,
        item: AclItem,
        behavior: AclDropBehavior,
    ) -> Result<()> {
        self.change_schema_acl(name, AclChange::revoke(item, behavior))
    }

    fn change_schema_acl(&self, name: &str, change: AclChange) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.local(&*view),
            tx: self.tx,
        };
        let oid = writer.read.namespace(name)?.ok_or(Error::SchemaNotFound)?;
        // pg_catalog, public and information_schema are seed-verified on
        // restart; pg_init_privs arrives with the privilege views before
        // they become editable.
        if oid.0 < FIRST {
            return Err(Error::ProtectedCatalog);
        }
        let before = writer.read.require::<Namespace>(oid)?;
        let roles = grantee_roles(self.tx, change.item.grantee)?;
        let acl = change.apply_stored(
            before.nspacl.as_ref(),
            ObjectType::Schema,
            before.nspowner,
            &|oid| roles.has_privs_of(oid),
        )?;
        let mut after = before.clone();
        after.nspacl = acl;
        writer.change(Some(&before), Some(&after))
    }

    pub fn set_default_acl(
        &self,
        role: Oid,
        namespace: Oid,
        objtype: char,
        item: AclItem,
        modechg: AclModeChg,
    ) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.local(&*view),
            tx: self.tx,
        };
        let existing = writer.read.default_acl(role, namespace, objtype)?;
        let old = existing
            .as_ref()
            .map(|row| row.defaclacl.clone())
            .unwrap_or_default();
        let roles = grantee_roles(self.tx, item.grantee)?;
        let new = aclupdate(
            &old,
            item,
            modechg,
            role,
            AclDropBehavior::Restrict,
            &|oid| roles.has_privs_of(oid),
        )
        .map_err(|_| Error::DependentPrivileges)?;
        match existing {
            Some(row) => {
                let mut updated = row.clone();
                updated.defaclacl = new;
                writer.change(Some(&row), Some(&updated))
            }
            None => writer.insert(&DefaultAcl {
                oid: writer.oid()?,
                defaclrole: role,
                defaclnamespace: namespace,
                defaclobjtype: objtype.to_string(),
                defaclacl: new,
            }),
        }
    }

    /// Resolve a table and take the lock `GRANT`/`REVOKE` uses.
    ///
    /// Unlike [`CatalogEdit::table`], the lookup reads a snapshot that includes
    /// this transaction's own writes, so a table created earlier in the same
    /// transaction can be granted on. The row is re-read after the lock wait.
    fn lock_class_for_acl(&self, name: TableName<'_>) -> Result<Class> {
        let view = self.tx.view()?;
        let reader = self.catalog.local(&*view);
        let namespace = reader
            .namespace(name.schema)?
            .ok_or(Error::SchemaNotFound)?;
        let class = reader
            .class(name.table, namespace)?
            .ok_or(Error::TableNotFound)?;
        if class.relkind != "r" {
            return Err(Error::WrongObjectType);
        }
        // System catalog rows are seed-verified on restart; pg_init_privs
        // arrives with the privilege views before they become editable.
        if class.oid.0 < FIRST {
            return Err(Error::ProtectedCatalog);
        }
        self.catalog.lock_relation(
            self.tx,
            class.oid,
            catalog_storage::ObjectLockMode::AccessExclusive,
            false,
        )?;
        let view = self.tx.view()?;
        self.catalog.local(&*view).require::<Class>(class.oid)
    }

    /// Replace a `pg_class` row that was read from a snapshot including this
    /// transaction's writes, so the before-image matches what the writer sees.
    fn write_class(&self, before: &Class, after: Class) -> Result<()> {
        let view = self.tx.view()?;
        crate::Writer {
            read: self.catalog.local(&*view),
            tx: self.tx,
        }
        .change(Some(before), Some(&after))
    }
}

impl ClusterEdit<'_> {
    /// Grant privileges on a database.
    pub fn grant_database(&self, name: &str, item: AclItem) -> Result<()> {
        self.change_database_acl(name, AclChange::grant(item))
    }

    /// Revoke privileges on a database.
    pub fn revoke_database(
        &self,
        name: &str,
        item: AclItem,
        behavior: AclDropBehavior,
    ) -> Result<()> {
        self.change_database_acl(name, AclChange::revoke(item, behavior))
    }

    fn change_database_acl(&self, name: &str, change: AclChange) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let before = writer
            .read
            .lookup::<Database>(Oid(2671), name.as_bytes())?
            .ok_or(Error::DatabaseNotFound)?;
        let roles = grantee_roles(self.tx, change.item.grantee)?;
        let acl = change.apply_stored(
            before.datacl.as_ref(),
            ObjectType::Database,
            before.datdba,
            &|oid| roles.has_privs_of(oid),
        )?;
        let mut after = before.clone();
        after.datacl = acl;
        writer.change(Some(&before), Some(&after))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::races::store;
    use catalog_types::acl::{
        ACL_ALL_RIGHTS_RELATION, ACL_CONNECT, ACL_SELECT, ACL_USAGE, AclItem,
    };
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
            .create_role("alice", crate::RoleOptions::default())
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
            .create_role("alice", crate::RoleOptions::default())
            .unwrap();
        let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
        db.edit(&engine.catalog_transaction(&tx), &snapshot).create_schema("app", false).unwrap();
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
            .create_role("alice", crate::RoleOptions::default())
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
            .create_role("alice", crate::RoleOptions::default())
            .unwrap();
        let bob = catalog
            .edit(&engine.catalog_transaction(&tx), &snapshot)
            .create_role("bob", crate::RoleOptions::default())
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
            db.edit(&engine.catalog_transaction(&tx), &snapshot).revoke_table(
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
            .create_role("alice", crate::RoleOptions::default())
            .unwrap();
        let bob = catalog
            .edit(&engine.catalog_transaction(&tx), &snapshot)
            .create_role("bob", crate::RoleOptions::default())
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
            .create_role("alice", crate::RoleOptions::default())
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
            db.edit(&engine.catalog_transaction(&tx), &snapshot).grant_column(
                table,
                "missing",
                AclItem::new(Oid(20), Oid(10), 0, 0)
            ),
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
        db.edit(&engine.catalog_transaction(&tx), &snapshot).create_schema("app", false).unwrap();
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
}
