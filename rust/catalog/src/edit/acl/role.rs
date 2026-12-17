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
    /// Already a SCRAM verifier, never the plaintext password.
    pub password: Option<String>,
    pub valid_until: Option<String>,
    pub config: Option<String>,
    pub in_roles: Vec<String>,
    pub admin_roles: Vec<String>,
}

impl ClusterEdit<'_> {
    pub fn create_role(&self, name: &str, options: RoleOptions) -> Result<Oid> {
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
            rolpassword: options.password,
            rolvaliduntil: options.valid_until,
            rolbypassrls: options.bypass_rls.unwrap_or(false).into(),
            rolconfig: options.config,
        })?;
        for role in options.in_roles {
            let role_oid = writer
                .read
                .lookup::<Role>(Oid(2676), role.as_bytes())?
                .ok_or(Error::UndefinedRole)?
                .oid;
            self.grant_role(role_oid, oid, Oid(10), false, true, true)?;
        }
        for role in options.admin_roles {
            let role_oid = writer
                .read
                .lookup::<Role>(Oid(2676), role.as_bytes())?
                .ok_or(Error::UndefinedRole)?
                .oid;
            self.grant_role(role_oid, oid, Oid(10), true, true, true)?;
        }
        Ok(oid)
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
        _cascade: bool,
    ) -> Result<()> {
        let view = self.tx.view()?;
        let writer = crate::Writer {
            read: self.catalog.shared(&*view),
            tx: self.tx,
        };
        let row = writer
            .read
            .children::<Membership>(Oid(2694), role)?
            .into_iter()
            .find(|membership| membership.member == member && membership.grantor == grantor)
            .ok_or(Error::UndefinedObject)?;
        if admin_only {
            let mut updated = row.clone();
            updated.admin_option = 0;
            writer.change(Some(&row), Some(&updated))
        } else {
            writer.remove(&row)
        }
    }

    /// Drop a role and every membership that mentions it.
    ///
    /// P1 intentionally does not scan object ownership or ACL dependencies in
    /// every database; the full pg_shdepend check is a later phase.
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
        let role = edit.create_role("reader", RoleOptions::default()).unwrap();
        let alice = edit.create_role("alice", RoleOptions::default()).unwrap();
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
        assert!(
            reader
                .lookup::<Role>(Oid(2676), b"alice")
                .unwrap()
                .is_none()
        );
        assert!(
            reader
                .children::<Membership>(Oid(2694), role)
                .unwrap()
                .into_iter()
                .all(|membership| membership.member != alice)
        );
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
        edit.create_role("alice", RoleOptions::default()).unwrap();
        assert!(matches!(
            edit.create_role("alice", RoleOptions::default()),
            Err(Error::DuplicateRole)
        ));
        engine.abort(&tx).unwrap();
    }
}
