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

//! Role and membership mutations.

use super::*;
use crate::Result;

/// PostgreSQL `CREATE ROLE` options. `None` means "use the default".
#[derive(Clone, Debug, Default)]
pub struct RoleOptions {
    pub superuser: Option<bool>,
    pub inherit: Option<bool>,
    pub create_role: Option<bool>,
    pub create_db: Option<bool>,
    pub login: Option<bool>,
    pub replication: Option<bool>,
    pub bypass_rls: Option<bool>,
    pub connlimit: Option<i64>,
    /// `None` keeps the password as it is (absent for a new role),
    /// `Some(None)` is `PASSWORD NULL`, and `Some(Some(verifier))` stores a
    /// SCRAM verifier, never the plaintext password.
    pub password: Option<Option<String>>,
    pub valid_until: Option<String>,
    pub config: Option<String>,
    pub in_roles: Vec<String>,
    /// `ROLE`: these roles become members of the new role.
    pub roles: Vec<String>,
    pub admin_roles: Vec<String>,
}

impl ClusterEdit<'_> {
    /// Create a role. `grantor` is the role creating it: it is recorded as
    /// the grantor of the memberships the options request, and unless it is
    /// a superuser it receives the admin option on the new role, as in
    /// PostgreSQL 16.
    pub fn create_role(&self, name: &str, grantor: Oid, options: RoleOptions) -> Result<Oid> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        if writer
            .read
            .lookup::<Role>(Oid(2676), name.as_bytes())?
            .is_some()
        {
            return Err(Error::DuplicateRole);
        }
        let oid = writer.oid()?;
        writer.insert(&Role {
            oid,
            rolname: name.into(),
            rolsuper: options.superuser.unwrap_or(false).into(),
            rolcanlogin: options.login.unwrap_or(false).into(),
            rolinherit: options.inherit.unwrap_or(true).into(),
            rolcreaterole: options.create_role.unwrap_or(false).into(),
            rolcreatedb: options.create_db.unwrap_or(false).into(),
            rolreplication: options.replication.unwrap_or(false).into(),
            rolconnlimit: options.connlimit.unwrap_or(-1),
            rolpassword: options.password.flatten(),
            rolvaliduntil: options.valid_until,
            rolbypassrls: options.bypass_rls.unwrap_or(false).into(),
            rolconfig: options.config,
        })?;
        let root = Oid(10);
        let lookup = |name: &str| {
            writer
                .read
                .lookup::<Role>(Oid(2676), name.as_bytes())?
                .ok_or(Error::UndefinedRole)
        };
        for name in options.in_roles {
            self.grant_role(lookup(&name)?.oid, oid, grantor, false, true, true)?;
        }
        for name in options.roles {
            self.grant_role(oid, lookup(&name)?.oid, grantor, false, true, true)?;
        }
        for name in options.admin_roles {
            self.grant_role(oid, lookup(&name)?.oid, grantor, true, true, true)?;
        }
        if writer.read.require::<Role>(grantor)?.rolsuper == 0 {
            self.grant_role(oid, grantor, root, true, false, false)?;
        }
        Ok(oid)
    }

    /// Apply `ALTER ROLE` options. Options left as `None` keep their value.
    pub fn alter_role(&self, name: &str, options: RoleOptions) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let before = writer
            .read
            .lookup::<Role>(Oid(2676), name.as_bytes())?
            .ok_or(Error::UndefinedRole)?;
        let mut after = before.clone();
        if let Some(value) = options.superuser {
            after.rolsuper = value.into();
        }
        if let Some(value) = options.inherit {
            after.rolinherit = value.into();
        }
        if let Some(value) = options.create_role {
            after.rolcreaterole = value.into();
        }
        if let Some(value) = options.create_db {
            after.rolcreatedb = value.into();
        }
        if let Some(value) = options.login {
            after.rolcanlogin = value.into();
        }
        if let Some(value) = options.replication {
            after.rolreplication = value.into();
        }
        if let Some(value) = options.bypass_rls {
            after.rolbypassrls = value.into();
        }
        if let Some(value) = options.connlimit {
            after.rolconnlimit = value;
        }
        if let Some(value) = options.password {
            after.rolpassword = value;
        }
        if let Some(value) = options.valid_until {
            after.rolvaliduntil = Some(value);
        }
        if let Some(value) = options.config {
            after.rolconfig = Some(value);
        }
        writer.change(Some(&before), Some(&after))
    }

    /// Rename a role. Memberships follow the OID, so only the name changes.
    pub fn rename_role(&self, name: &str, new_name: &str) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let before = writer
            .read
            .lookup::<Role>(Oid(2676), name.as_bytes())?
            .ok_or(Error::UndefinedRole)?;
        if writer
            .read
            .lookup::<Role>(Oid(2676), new_name.as_bytes())?
            .is_some()
        {
            return Err(Error::DuplicateRole);
        }
        let mut after = before.clone();
        after.rolname = new_name.into();
        writer.change(Some(&before), Some(&after))
    }

    pub fn grant_role(
        &self,
        role: Oid,
        member: Oid,
        grantor: Oid,
        admin: bool,
        inherit: bool,
        set: bool,
    ) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let existing = writer
            .read
            .children::<Membership>(Oid(2694), role)?
            .into_iter()
            .find(|membership| membership.member == member && membership.grantor == grantor);
        match existing {
            Some(row) => {
                let mut updated = row.clone();
                updated.admin_option |= i64::from(admin);
                updated.inherit_option |= i64::from(inherit);
                updated.set_option |= i64::from(set);
                writer.change(Some(&row), Some(&updated))
            }
            None => writer.insert(&Membership {
                oid: writer.oid()?,
                roleid: role,
                member,
                grantor,
                admin_option: admin.into(),
                inherit_option: inherit.into(),
                set_option: set.into(),
            }),
        }
    }

    pub fn revoke_role(
        &self,
        role: Oid,
        member: Oid,
        grantor: Oid,
        admin_only: bool,
        cascade: bool,
    ) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let rows = writer.read.children::<Membership>(Oid(2694), role)?;
        let row = rows
            .iter()
            .find(|membership| membership.member == member && membership.grantor == grantor)
            .ok_or(Error::UndefinedObject)?;
        if admin_only {
            let mut updated = row.clone();
            updated.admin_option = 0;
            writer.change(Some(row), Some(&updated))
        } else {
            writer.remove(row)?;
            // A cascading revoke also takes back what the member granted
            // onward: the memberships of this role it recorded as grantor.
            if cascade {
                for granted in rows
                    .iter()
                    .filter(|membership| membership.grantor == member)
                {
                    writer.remove(granted)?;
                }
            }
            Ok(())
        }
    }

    /// Drop a role and every membership that mentions it.
    ///
    /// Databases the role owns refuse the drop here; the session also asks
    /// [`CatalogEdit::require_unowned_role`] about the current database.
    /// Objects in other databases and ACL entries await pg_shdepend.
    pub fn drop_role(&self, name: &str) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let role = writer
            .read
            .lookup::<Role>(Oid(2676), name.as_bytes())?
            .ok_or(Error::UndefinedRole)?;
        if writer
            .read
            .all::<Database>()?
            .iter()
            .any(|database| database.datdba == role.oid)
        {
            return Err(Error::DependentObjects);
        }
        for membership in writer.read.all::<Membership>()? {
            if membership.roleid == role.oid
                || membership.member == role.oid
                || membership.grantor == role.oid
            {
                writer.remove(&membership)?;
            }
        }
        writer.remove(&role)
    }
}

impl CatalogEdit<'_> {
    /// Refuse to drop a role that owns something in this database.
    pub fn require_unowned_role(&self, role: Oid) -> Result<()> {
        let view = self.tx.view()?;
        let reader = self.catalog.local(&*view);
        let owned = reader
            .all::<Namespace>()?
            .into_iter()
            .any(|namespace| namespace.nspowner == role)
            || reader
                .all::<Class>()?
                .into_iter()
                .any(|class| class.relowner == role);
        match owned {
            true => Err(Error::DependentObjects),
            false => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::races::store;
    use engine::Isolation;

    #[test]
    fn create_grant_revoke_and_drop_role() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        let role = edit
            .create_role("reader", Oid(10), RoleOptions::default())
            .unwrap();
        let alice = edit
            .create_role("alice", Oid(10), RoleOptions::default())
            .unwrap();
        edit.grant_role(role, alice, Oid(10), false, true, true)
            .unwrap();
        edit.grant_role(role, alice, Oid(10), true, false, false)
            .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let reader = catalog.shared(&snapshot);
        let membership = reader
            .children::<Membership>(Oid(2694), role)
            .unwrap()
            .into_iter()
            .find(|membership| membership.member == alice)
            .expect("membership");
        assert_eq!(membership.admin_option, 1);
        assert_eq!(membership.inherit_option, 1);
        assert_eq!(membership.set_option, 1);

        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        edit.revoke_role(role, alice, Oid(10), true, false).unwrap();
        engine.commit(&tx).unwrap();
        let snapshot = engine.snapshot(None).unwrap();
        let reader = catalog.shared(&snapshot);
        let membership = reader
            .children::<Membership>(Oid(2694), role)
            .unwrap()
            .into_iter()
            .find(|membership| membership.member == alice)
            .expect("membership");
        assert_eq!(membership.admin_option, 0);

        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        catalog
            .edit(&engine.catalog_transaction(&tx), &snapshot)
            .drop_role("alice")
            .unwrap();
        engine.commit(&tx).unwrap();
        let snapshot = engine.snapshot(None).unwrap();
        let reader = catalog.shared(&snapshot);
        assert!(reader
            .lookup::<Role>(Oid(2676), b"alice")
            .unwrap()
            .is_none());
        assert!(reader
            .children::<Membership>(Oid(2694), role)
            .unwrap()
            .into_iter()
            .all(|membership| membership.member != alice));
    }

    #[test]
    fn duplicate_role_name_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        edit.create_role("alice", Oid(10), RoleOptions::default())
            .unwrap();
        assert!(matches!(
            edit.create_role("alice", Oid(10), RoleOptions::default()),
            Err(Error::DuplicateRole)
        ));
        engine.abort(&tx).unwrap();
    }

    #[test]
    fn creator_without_superuser_receives_the_admin_option() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        let manager = edit
            .create_role(
                "manager",
                Oid(10),
                RoleOptions {
                    create_role: Some(true),
                    ..RoleOptions::default()
                },
            )
            .unwrap();
        let member = edit
            .create_role("member", manager, RoleOptions::default())
            .unwrap();
        let reader = edit
            .create_role(
                "reader",
                manager,
                RoleOptions {
                    in_roles: vec!["manager".into()],
                    roles: vec!["member".into()],
                    ..RoleOptions::default()
                },
            )
            .unwrap();
        // A superuser creates roles without taking the admin option.
        let plain = edit
            .create_role("plain", Oid(10), RoleOptions::default())
            .unwrap();
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let rows = catalog.shared(&snapshot).all::<Membership>().unwrap();
        let find = |role: Oid, member: Oid, grantor: Oid| {
            rows.iter()
                .find(|row| row.roleid == role && row.member == member && row.grantor == grantor)
                .cloned()
        };
        // IN ROLE is granted by the creator, as the creator recorded it.
        let inherited = find(manager, reader, manager).expect("IN ROLE membership");
        assert_eq!(
            (
                inherited.admin_option,
                inherited.inherit_option,
                inherited.set_option
            ),
            (0, 1, 1)
        );
        // ROLE r makes r a member of the new role.
        let granted = find(reader, member, manager).expect("ROLE membership");
        assert_eq!(
            (
                granted.admin_option,
                granted.inherit_option,
                granted.set_option
            ),
            (0, 1, 1)
        );
        // The creating role receives only the admin option.
        let admin = find(reader, manager, Oid(10)).expect("creator admin option");
        assert_eq!(
            (admin.admin_option, admin.inherit_option, admin.set_option),
            (1, 0, 0)
        );
        assert!(rows.iter().all(|row| row.roleid != plain));
    }

    #[test]
    fn alter_role_changes_only_named_attributes_and_renames() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        edit.create_role("alice", Oid(10), RoleOptions::default())
            .unwrap();
        edit.alter_role(
            "alice",
            RoleOptions {
                login: Some(true),
                connlimit: Some(2),
                password: Some(Some("SCRAM-SHA-256$4096:AAAA$AAAA:AAAA".into())),
                valid_until: Some("2030-01-01".into()),
                ..RoleOptions::default()
            },
        )
        .unwrap();
        let view = changes.view().unwrap();
        let alice = catalog.role(&*view, "alice").unwrap().unwrap().oid;
        assert_eq!(
            catalog
                .shared(&*view)
                .require::<Role>(alice)
                .unwrap()
                .rolpassword
                .as_deref(),
            Some("SCRAM-SHA-256$4096:AAAA$AAAA:AAAA")
        );
        edit.rename_role("alice", "alicia").unwrap();
        assert!(matches!(
            edit.rename_role("alicia", "alicia"),
            Err(Error::DuplicateRole)
        ));
        // PASSWORD NULL clears the verifier; other attributes stay.
        edit.alter_role(
            "alicia",
            RoleOptions {
                password: Some(None),
                ..RoleOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            edit.alter_role("alice", RoleOptions::default()),
            Err(Error::UndefinedRole)
        ));
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let role = catalog.role(&snapshot, "alicia").unwrap().unwrap();
        assert!(role.login);
        assert_eq!(role.connlimit, 2);
        assert!(!role.superuser && role.inherit && !role.create_role && !role.create_db);
        assert_eq!(
            catalog
                .shared(&snapshot)
                .require::<Role>(role.oid)
                .unwrap()
                .rolpassword,
            None
        );
        assert_eq!(role.valid_until.as_deref(), Some("2030-01-01"));
        assert!(catalog.role(&snapshot, "alice").unwrap().is_none());
    }

    #[test]
    fn revoke_role_cascade_removes_onward_grants() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        let reader = edit
            .create_role("reader", Oid(10), RoleOptions::default())
            .unwrap();
        let alice = edit
            .create_role("alice", Oid(10), RoleOptions::default())
            .unwrap();
        let bob = edit
            .create_role("bob", Oid(10), RoleOptions::default())
            .unwrap();
        edit.grant_role(reader, alice, Oid(10), true, true, true)
            .unwrap();
        edit.grant_role(reader, bob, alice, false, true, true)
            .unwrap();
        edit.grant_role(reader, bob, Oid(10), false, true, true)
            .unwrap();
        edit.revoke_role(reader, alice, Oid(10), false, true)
            .unwrap();
        assert!(matches!(
            edit.revoke_role(reader, alice, Oid(10), false, false),
            Err(Error::UndefinedObject)
        ));
        engine.commit(&tx).unwrap();

        let snapshot = engine.snapshot(None).unwrap();
        let rows = catalog
            .shared(&snapshot)
            .children::<Membership>(Oid(2694), reader)
            .unwrap();
        assert!(rows.iter().all(|row| row.member != alice));
        // bob keeps the membership root granted, loses the one alice granted.
        assert_eq!(
            rows.iter()
                .filter(|row| row.member == bob)
                .map(|row| row.grantor)
                .collect::<Vec<_>>(),
            [Oid(10)]
        );
    }

    #[test]
    fn drop_role_refuses_while_the_role_owns_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = store(tmp.path());
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let catalog = ClusterCatalog;
        let changes = engine.catalog_transaction(&tx);
        let edit = catalog.edit(&changes, &snapshot);
        let alice = edit
            .create_role("alice", Oid(10), RoleOptions::default())
            .unwrap();
        // root owns the default database and every system namespace.
        assert!(matches!(
            edit.drop_role("root"),
            Err(Error::DependentObjects)
        ));
        let db = catalog.database(&snapshot, DEFAULT_DATABASE).unwrap();
        let local = db.edit(&changes, &snapshot);
        assert!(matches!(
            local.require_unowned_role(Oid(10)),
            Err(Error::DependentObjects)
        ));
        local.require_unowned_role(alice).unwrap();
        edit.drop_role("alice").unwrap();
        engine.commit(&tx).unwrap();
        let snapshot = engine.snapshot(None).unwrap();
        assert!(catalog.role(&snapshot, "alice").unwrap().is_none());
        assert!(catalog.role(&snapshot, "root").unwrap().is_some());
    }
}
