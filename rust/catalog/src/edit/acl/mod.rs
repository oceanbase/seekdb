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
    if ClusterCatalog
        .shared(&*view)
        .get::<Role>(grantee)?
        .is_none()
    {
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
        // Tables and views carry an ACL in pg_class; indexes and sequences
        // get here only by mistake, since no statement grants on them yet.
        if !matches!(class.relkind.as_str(), "r" | "v") {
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

mod role;

pub use role::RoleOptions;

#[cfg(test)]
mod tests;
