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

//! Role lookups for sessions and authorization checks.

use catalog_storage::View;

use crate::{ClusterCatalog, Error, Oid, Result, Role};

/// The attributes of one `pg_authid` row a session can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleAttributes {
    pub oid: Oid,
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub create_role: bool,
    pub create_db: bool,
    pub login: bool,
    pub replication: bool,
    pub bypass_rls: bool,
    pub connlimit: i64,
    pub valid_until: Option<String>,
}

impl From<Role> for RoleAttributes {
    fn from(role: Role) -> Self {
        Self {
            oid: role.oid,
            name: role.rolname,
            superuser: role.rolsuper != 0,
            inherit: role.rolinherit != 0,
            create_role: role.rolcreaterole != 0,
            create_db: role.rolcreatedb != 0,
            login: role.rolcanlogin != 0,
            replication: role.rolreplication != 0,
            bypass_rls: role.rolbypassrls != 0,
            connlimit: role.rolconnlimit,
            valid_until: role.rolvaliduntil,
        }
    }
}

impl ClusterCatalog {
    /// Look a role up by name, the way a statement names it.
    pub fn role(&self, snapshot: &dyn View, name: &str) -> Result<Option<RoleAttributes>> {
        Ok(self
            .shared(snapshot)
            .lookup::<Role>(Oid(2676), name.as_bytes())?
            .map(Into::into))
    }

    /// Look a role up by OID.
    pub fn role_by_oid(&self, snapshot: &dyn View, oid: Oid) -> Result<Option<RoleAttributes>> {
        Ok(self.shared(snapshot).get::<Role>(oid)?.map(Into::into))
    }

    /// Every role, ordered by OID.
    pub fn roles(&self, snapshot: &dyn View) -> Result<Vec<RoleAttributes>> {
        let mut roles: Vec<RoleAttributes> = self
            .shared(snapshot)
            .all::<Role>()?
            .into_iter()
            .map(Into::into)
            .collect();
        roles.sort_by_key(|role| role.oid);
        Ok(roles)
    }
}

/// Resolve a named role or fail the way PostgreSQL reports a missing one.
pub fn require_role(snapshot: &dyn View, name: &str) -> Result<RoleAttributes> {
    ClusterCatalog
        .role(snapshot, name)?
        .ok_or(Error::UndefinedRole)
}
