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

//! The roles a session user can exercise.

use super::*;
use crate::{ClusterCatalog, Membership, Role};
use std::collections::BTreeSet;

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
