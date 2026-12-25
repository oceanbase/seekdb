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

//! Membership paths are different for INHERIT, SET ROLE and grants.
//! Only a direct ADMIN grant can support a downstream grantor.

use super::role::SUPERUSER;
use catalog_storage::ObjectLockMode;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Clone, Copy)]
pub struct MemberOptions {
    pub admin: Option<bool>,
    pub inherit: Option<bool>,
    pub set: Option<bool>,
}

#[derive(Clone, Copy)]
pub enum MembershipChange {
    Grant(MemberOptions),
    Revoke {
        options: MemberOptions,
        cascade: bool,
    },
}

pub struct MembershipRequest<'a> {
    pub roles: &'a [&'a str],
    pub members: &'a [&'a str],
    pub change: MembershipChange,
    pub grantor: Option<&'a str>,
    pub group: bool,
}

pub enum MembershipNotice {
    AlreadyGranted(String),
    NotGranted(String),
}

#[derive(Clone, Copy)]
enum Path {
    Member,
    Inherit,
    Set,
}

impl Path {
    fn follows(self, edge: &Membership) -> bool {
        match self {
            Self::Member => true,
            Self::Inherit => edge.inherit_option != 0,
            Self::Set => edge.set_option != 0,
        }
    }
}

impl Membership {
    fn grant_dependency(&self) -> Option<SharedDependency> {
        (self.grantor != SUPERUSER).then(|| SharedDependency {
            _key: i64::from(self.oid),
            dbid: Oid::INVALID,
            classid: Self::DEF.oid,
            objid: self.oid,
            objsubid: 0,
            refclassid: Role::DEF.oid,
            refobjid: self.grantor,
            deptype: "a".into(),
        })
    }
}

impl Reader<'_> {
    /// Start with the actor, then visit parents in breadth-first order.
    /// An inferred grantor must be the closest inherited administrator.
    fn walk_roles(
        self,
        start: Oid,
        path: Path,
        mut visit: impl FnMut(&Membership) -> bool,
    ) -> Result<(Vec<Oid>, Option<Oid>), Error> {
        // The database owner has one implicit membership in this database
        // only. It never supplies ADMIN and has no pg_auth_members row.
        let owner = if self.db != GLOBAL {
            self.get::<Database>(Oid(self.db.0))?.map(|db| db.datdba)
        } else {
            None
        };
        let mut queue = vec![start];
        let mut seen = BTreeSet::from([start]);
        let mut cursor = 0;
        while cursor < queue.len() {
            let member = queue[cursor];
            cursor += 1;
            for edge in self.children::<Membership>(Oid(2695), member)? {
                if visit(&edge) {
                    return Ok((queue, Some(member)));
                }
                if path.follows(&edge) && seen.insert(edge.roleid) {
                    queue.push(edge.roleid);
                }
            }
            if owner == Some(member) && seen.insert(Role::DATABASE_OWNER) {
                queue.push(Role::DATABASE_OWNER);
            }
        }
        Ok((queue, None))
    }

    fn reaches(self, member: Oid, role: Oid, path: Path) -> Result<bool, Error> {
        if member == role {
            return Ok(true);
        }
        let (visited, found) = self.walk_roles(member, path, |edge| {
            edge.roleid == role && path.follows(edge)
        })?;
        Ok(found.is_some() || (role == Role::DATABASE_OWNER && visited.contains(&role)))
    }

    pub(crate) fn inherits(self, member: Oid, role: Oid) -> Result<bool, Error> {
        self.reaches(member, role, Path::Inherit)
    }

    pub(super) fn inherited_roles(self, actor: Oid) -> Result<Vec<Oid>, Error> {
        Ok(self.walk_roles(actor, Path::Inherit, |_| false)?.0)
    }

    // pg_has_role inspects all membership paths. An actual GRANT must
    // select an administrator whose privileges the caller inherits.
    fn administrator(self, actor: Oid, role: Oid, path: Path) -> Result<Option<Oid>, Error> {
        if self.superuser(actor)? {
            return Ok(Some(SUPERUSER));
        }
        Ok(self
            .walk_roles(actor, path, |edge| {
                edge.roleid == role && edge.admin_option != 0
            })?
            .1)
    }

    pub(crate) fn role_privilege(
        self,
        actor: Oid,
        target: Oid,
        privilege: &str,
    ) -> Result<bool, Error> {
        let mut allowed = false;
        let actor_exists = self.get::<Role>(actor)?.is_some();
        for part in privilege.split(',') {
            let option = part.trim().to_ascii_uppercase();
            let (name, admin) = option
                .strip_suffix(" WITH ADMIN OPTION")
                .or_else(|| option.strip_suffix(" WITH GRANT OPTION"))
                .map_or((option.as_str(), false), |s| (s, true));
            let path = match name {
                "USAGE" => Path::Inherit,
                "SET" => Path::Set,
                "MEMBER" => Path::Member,
                _ => return Err(Error::InvalidRolePrivilege(part.trim().into())),
            };
            allowed |= if !actor_exists {
                !admin && actor == target
            } else if admin {
                self.administrator(actor, target, Path::Member)?.is_some()
            } else {
                self.superuser(actor)? || self.reaches(actor, target, path)?
            };
        }
        Ok(allowed)
    }

    pub(crate) fn verify_memberships(
        self,
        dependencies: &mut Vec<SharedDependency>,
    ) -> Result<(), Error> {
        for row in self.all::<Membership>()? {
            for id in [row.roleid, row.member, row.grantor] {
                self.require::<Role>(id)?;
            }
            if row.roleid == Role::DATABASE_OWNER || row.member == Role::DATABASE_OWNER
                || self.reaches(row.roleid, row.member, Path::Member)? {
                return Err(Error::InvalidCatalog);
            }
            if let Some(edge) = row.grant_dependency() {
                let slot = dependencies
                    .iter()
                    .position(|e| e == &edge)
                    .ok_or(Error::InvalidCatalog)?;
                dependencies.swap_remove(slot);
            }
        }
        Ok(())
    }
}

/// All direct grants for one target role. A member can have several
/// independent grantors. Only losing its last ADMIN path affects its grants.
type Grants = BTreeMap<(Oid, Oid), Membership>;

fn revoke_downstream(rows: &mut Grants, member: Oid, cascade: bool) -> Result<(), Error> {
    let mut pending = vec![member];
    while let Some(id) = pending.pop() {
        if rows.values().any(|m| m.member == id && m.admin_option != 0) {
            continue;
        }
        let children = rows
            .keys()
            .copied()
            .filter(|&(_, grantor)| grantor == id)
            .collect::<Vec<_>>();
        if !cascade && !children.is_empty() {
            return Err(Error::DependentPrivileges);
        }
        for key in children {
            if rows.remove(&key).is_some_and(|m| m.admin_option != 0) {
                pending.push(key.0);
            }
        }
    }
    Ok(())
}

impl Writer<'_> {
    pub(super) fn initial_members(
        self,
        actor: Oid,
        self_grant: MemberOptions,
        role: &Role,
        admins: &[&str],
        members: &[&str],
        parents: &[&str],
    ) -> Result<(), Error> {
        let mut rows = Grants::new();
        for &name in admins.iter().chain(members) {
            let member = self.read.role_id(name)?;
            if member == Role::DATABASE_OWNER {
                return Err(Error::DatabaseOwnerMember);
            }
            if let std::collections::btree_map::Entry::Vacant(slot) =
                rows.entry((member, SUPERUSER))
            {
                slot.insert(Membership {
                    oid: self.oid()?,
                    roleid: role.oid,
                    member,
                    grantor: SUPERUSER,
                    admin_option: admins.contains(&name).into(),
                    inherit_option: self.read.require::<Role>(member)?.rolinherit,
                    set_option: 1,
                });
            }
        }
        // A delegated creator can administer the new role without assuming
        // its identity or inheriting privileges on objects it later creates.
        if !self.read.superuser(actor)? {
            if let Some(grant) = rows.get_mut(&(actor, SUPERUSER)) {
                grant.admin_option = 1;
            } else {
                rows.insert((actor, SUPERUSER), Membership {
                    oid: self.oid()?, roleid: role.oid, member: actor, grantor: SUPERUSER,
                    admin_option: 1, inherit_option: 0, set_option: 0,
                });
            }
            // A second, independently revocable grant is made by the creator.
            if self_grant.set == Some(true) || self_grant.inherit == Some(true) {
                rows.insert((actor, actor), Membership {
                    oid: self.oid()?, roleid: role.oid, member: actor, grantor: actor,
                    admin_option: 0, inherit_option: self_grant.inherit.unwrap_or(false).into(),
                    set_option: self_grant.set.unwrap_or(false).into(),
                });
            }
        }
        // The new role is not visible on this statement snapshot. A new
        // cycle must run from a parent back to one of the initial members.
        let mut seen = BTreeSet::new();
        for &name in parents {
            let parent = self.read.role_id(name)?;
            if parent == Role::DATABASE_OWNER {
                return Err(Error::DatabaseOwnerTarget);
            }
            let target = self.read.require::<Role>(parent)?;
            if target.rolsuper != 0 && !self.read.superuser(actor)? {
                return Err(Error::RolePermission(format!(r#"grant role "{name}""#),
                    "Only roles with the SUPERUSER attribute may grant roles with the SUPERUSER attribute.".into()));
            }
            let grantor = self.read.grantor(actor, &target, None, true, false)?;
            if !seen.insert(parent) {
                continue;
            }
            for row in rows.values() {
                if self.read.reaches(parent, row.member, Path::Member)? {
                    let member = self.read.require::<Role>(row.member)?;
                    return Err(Error::MembershipCycle(role.rolname.clone(), member.rolname));
                }
            }
            self.insert_membership(&Membership {
                oid: self.oid()?,
                roleid: parent,
                member: role.oid,
                grantor,
                admin_option: 0,
                inherit_option: role.rolinherit,
                set_option: 1,
            })?;
        }
        for row in rows.values() {
            self.insert_membership(row)?;
        }
        Ok(())
    }

    fn insert_membership(self, row: &Membership) -> Result<(), Error> {
        self.insert(row)?;
        if let Some(edge) = row.grant_dependency() {
            self.insert(&edge)?;
        }
        Ok(())
    }

    fn delete_membership(self, row: &Membership) -> Result<(), Error> {
        if let Some(edge) = row.grant_dependency() {
            self.remove(&edge)?;
        }
        self.remove(row)
    }

    pub(super) fn revoke_memberships_by(self, grantor: Oid) -> Result<(), Error> {
        // DROP OWNED removes grants by grantor, not the recipient's downstream grants.
        let mut changes = MembershipWrites::default();
        for row in self.read.children::<Membership>(Oid(6302), grantor)? {
            changes.remove(row);
        }
        changes.lock(self)?.apply(self)
    }
}

/// One write set for explicit grants, cascading revokes and role cleanup.
/// Only changes to existing rows need a version check. Lock them in OID order
/// across the whole batch, before entering the shared catalog writer section.
#[derive(Default)]
pub(super) struct MembershipWrites {
    existing: BTreeMap<Oid, (Membership, Option<Membership>)>,
    inserts: Vec<Membership>,
}

pub(super) struct LockedMemberships(MembershipWrites);

impl MembershipWrites {
    fn remove(&mut self, row: Membership) {
        self.existing.insert(row.oid, (row, None));
    }

    fn extend(&mut self, mut old: Grants, new: Grants) {
        for (key, row) in new {
            match old.remove(&key) {
                Some(before) if before != row => {
                    self.existing.insert(before.oid, (before, Some(row)));
                }
                Some(_) => {}
                None => self.inserts.push(row),
            }
        }
        for row in old.into_values() {
            self.remove(row);
        }
    }

    pub(super) fn for_drop(read: Reader<'_>, dropping: &BTreeSet<Oid>) -> Result<Self, Error> {
        let mut changes = Self::default();
        for &id in dropping {
            for index in [Oid(2694), Oid(2695)] {
                for row in read.children::<Membership>(index, id)? {
                    changes.remove(row);
                }
            }
        }
        Ok(changes)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.existing.is_empty() && self.inserts.is_empty()
    }

    pub(super) fn contains(&self, oid: Oid) -> bool {
        self.existing.contains_key(&oid)
    }

    pub(super) fn lock(self, writer: Writer<'_>) -> Result<LockedMemberships, Error> {
        for &id in self.existing.keys() {
            writer.lock_catalog_row(Membership::DEF.tablet(GLOBAL), id)?;
        }
        Ok(LockedMemberships(self))
    }
}

impl LockedMemberships {
    // Existing rows are version-locked. A revoke cannot create a cycle,
    // and its target lock already protects paths crossing the removed edge.
    fn protect_grants(&self, tx: &dyn Edit) -> error::Result<()> {
        let inserts = &self.0.inserts;
        if inserts.is_empty() {
            return Ok(());
        }
        let grantors = inserts.iter().map(|row| row.grantor).collect::<BTreeSet<_>>();
        for id in grantors {
            if id != SUPERUSER {
                lock_or_retry(tx, role::role_object(id)?, ObjectLockMode::AccessShare)?;
            }
        }
        let parents = inserts.iter().map(|r| r.roleid).collect();
        let members = inserts.iter().map(|r| r.member).collect();
        lock_membership_paths(tx, &parents, &members)
    }

    pub(super) fn apply(self, writer: Writer<'_>) -> Result<(), Error> {
        for (before, after) in self.0.existing.into_values() {
            match after {
                Some(row) => writer.change(Some(&before), Some(&row))?,
                None => writer.delete_membership(&before)?,
            }
        }
        // Only decide cycles after serialization. A pending grant can close
        // a path across databases, and a pending revoke can break one.
        for row in self.0.inserts {
            // A member or grantor may have disappeared while other rows
            // were being locked. Never resolve a replacement by name.
            for id in [row.member, row.grantor] {
                writer.read.get::<Role>(id)?.ok_or(Error::ConcurrentRoleDrop(id))?;
            }
            if writer.read.reaches(row.roleid, row.member, Path::Member)? {
                let role = writer.read.require::<Role>(row.roleid)?;
                let member = writer.read.require::<Role>(row.member)?;
                return Err(Error::MembershipCycle(role.rolname, member.rolname));
            }
            writer.insert_membership(&row)?;
        }
        Ok(())
    }
}

impl Reader<'_> {
    fn grantor(
        self,
        actor: Oid,
        role: &Role,
        explicit: Option<&str>,
        granting: bool,
        group: bool,
    ) -> Result<Oid, Error> {
        let verb = if granting { "grant" } else { "revoke" };
        let Some(best) = self.administrator(actor, role.oid, Path::Inherit)? else {
            let action = if group {
                "alter role".into()
            } else {
                format!(r#"{verb} role "{}""#, role.rolname)
            };
            let operation = if group {
                "add or drop members".into()
            } else {
                format!("{verb} this role")
            };
            return Err(Error::RolePermission(
                action,
                format!(
                    r#"Only roles with the ADMIN option on role "{}" may {operation}."#,
                    role.rolname
                ),
            ));
        };
        let Some(name) = explicit else {
            return Ok(best);
        };
        let id = self.role_id(name)?;
        let action = if granting {
            format!(r#"grant privileges as role "{name}""#)
        } else {
            format!(r#"revoke privileges granted by role "{name}""#)
        };
        if !self.superuser(actor)? && !self.inherits(actor, id)? {
            let operation = if granting {
                "grant privileges as"
            } else {
                "revoke privileges granted by"
            };
            return Err(Error::RolePermission(
                action,
                format!(
                    r#"Only roles with privileges of role "{name}" may {operation} this role."#
                ),
            ));
        }
        if granting
            && id != SUPERUSER
            && self.administrator(id, role.oid, Path::Inherit)? != Some(id)
        {
            return Err(Error::RolePermission(
                action,
                format!(
                    r#"The grantor must have the ADMIN option on role "{}"."#,
                    role.rolname
                ),
            ));
        }
        Ok(id)
    }
}

/// Bind identities and check grantors before waiting, as in AddRoleMems
/// and DelRoleMems. Only targets serialize changes to their ADMIN paths.
struct BoundMemberships<'a> {
    targets: Vec<(Role, Oid)>,
    members: Vec<(&'a str, Oid)>,
    target_ids: BTreeSet<Oid>,
    change: MembershipChange,
}

impl<'a> MembershipRequest<'a> {
    fn bind(self, read: Reader<'_>, actor: Oid) -> Result<BoundMemberships<'a>, Error> {
        let members = self.members.iter().map(|&name| Ok((name, read.role_id(name)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let mut targets = Vec::new();
        let mut target_ids = BTreeSet::new();
        let granting = matches!(self.change, MembershipChange::Grant(_));
        for &name in self.roles {
            let id = read.role_id(name)?;
            if target_ids.insert(id) {
                if granting && id == Role::DATABASE_OWNER {
                    return Err(Error::DatabaseOwnerTarget);
                }
                let role = read.require::<Role>(id)?;
                let grantor = read.grantor(actor, &role, self.grantor, granting, self.group)?;
                targets.push((role, grantor));
            }
        }
        if granting && members.iter().any(|(_, id)| *id == Role::DATABASE_OWNER) {
            return Err(Error::DatabaseOwnerMember);
        }
        Ok(BoundMemberships { targets, members, target_ids, change: self.change })
    }
}

// Adding member -> parent changes the outgoing edges of member. Protect
// that vertex and every vertex whose outgoing edges the cycle check reads.
// A concurrent extension of a path must therefore share a role lock with us,
// even if the two new edges have disjoint endpoints in different databases.
fn lock_membership_paths(
    tx: &dyn Edit, parents: &BTreeSet<Oid>, members: &BTreeSet<Oid>,
) -> error::Result<()> {
    let mut locked = BTreeSet::new();
    let mut needed = members.clone();
    loop {
        // A new role with only parents cannot connect two existing paths.
        if members.is_empty() {
            needed.extend(parents);
        } else {
            let snapshot = tx.view()?;
            let read = ClusterCatalog.shared(snapshot.as_ref());
            for &parent in parents {
                needed.extend(read.walk_roles(parent, Path::Member, |_| false)?.0);
            }
        }
        // A writer may have committed between traversal and acquisition.
        // Finish only when a fresh traversal is covered by locks we hold.
        if needed.is_subset(&locked) {
            return Ok(());
        }
        for &id in needed.difference(&locked) {
            lock_or_retry(tx, role::role_object(id)?, ObjectLockMode::ShareUpdateExclusive)?;
        }
        locked.append(&mut needed);
    }
}

impl DatabaseCatalog<'_> {
    pub fn lock_role_creation(
        &self, tx: &impl catalog_storage::SchemaChange, actor: Oid, definition: &RoleDefinition<'_>,
    ) -> error::Result<()> {
        // The unique name index handles concurrent creates. Initial grants
        // reference existing roles, never the shared settings catalog.
        if actor == SUPERUSER && definition.parents.is_empty() && definition.members.is_empty() && definition.admins.is_empty() {
            return Ok(());
        }
        let initial = tx.view()?;
        let read = ClusterCatalog.shared(initial.as_ref());
        // Check the creator and name before looking up or waiting for any member.
        read.check_role_creation(actor, definition.name)?;
        let parents = definition.parents.iter().map(|name| read.role_id(name)).collect::<Result<_, _>>()?;
        let mut members = BTreeSet::new();
        if !read.superuser(actor)? {
            members.insert(actor);
        }
        for &name in definition.admins.iter().chain(&definition.members) {
            if name == definition.name {
                return Err(Error::MembershipCycle(name.into(), name.into()).into());
            }
            members.insert(read.role_id(name)?);
        }
        with_lock_retry(tx, || lock_membership_paths(tx, &parents, &members))?;
        let current = tx.view()?;
        let read = ClusterCatalog.shared(current.as_ref());
        for &id in parents.union(&members) {
            read.get::<Role>(id)?.ok_or(Error::ConcurrentRoleDrop(id))?;
        }
        Ok(())
    }

    pub fn change_memberships(
        &self, tx: &impl catalog_storage::SchemaChange, actor: Oid, request: MembershipRequest<'_>,
    ) -> error::Result<Vec<MembershipNotice>> {
        let initial = tx.view()?;
        let bound = request.bind(ClusterCatalog.shared(initial.as_ref()), actor)?;
        let (locked, notices) = with_lock_retry(tx, || {
            let edit = ClusterCatalog.edit(tx, initial.as_ref());
            for &id in &bound.target_ids {
                edit.lock_role(id, ObjectLockMode::ShareUpdateExclusive)?;
            }
            let current = tx.view()?;
            let edit = ClusterCatalog.edit(tx, current.as_ref());
            let writer = edit.shared();
            for id in bound.target_ids.iter().copied()
                .chain(bound.members.iter().map(|&(_, id)| id))
                .chain(bound.targets.iter().map(|&(_, grantor)| grantor))
            {
                writer.read.get::<Role>(id)?.ok_or(Error::ConcurrentRoleDrop(id))?;
            }
            let mut changes = MembershipWrites::default();
            let mut notices = Vec::new();
            for (role, grantor) in &bound.targets {
                writer.plan_memberships(role, *grantor, &bound.members, bound.change, &mut changes, &mut notices)?;
            }
            let locked = changes.lock(writer)?;
            locked.protect_grants(tx)?;
            Ok((locked, notices))
        })?;

        let current = tx.view()?;
        let edit = ClusterCatalog.edit(tx, current.as_ref());
        let writer = edit.shared();
        locked.apply(writer)?;
        Ok(notices)
    }
}

impl Writer<'_> {
    fn plan_memberships(
        self, role: &Role, grantor: Oid, members: &[(&str, Oid)], change: MembershipChange,
        changes: &mut MembershipWrites, notices: &mut Vec<MembershipNotice>,
    ) -> Result<(), Error> {
        let name = role.rolname.as_str();
        let read = self.read;
        let by = read.require::<Role>(grantor)?.rolname;
        let old: Grants = read
            .children::<Membership>(Oid(2694), role.oid)?
            .into_iter()
            .map(|row| ((row.member, row.grantor), row))
            .collect();
        let mut rows = old.clone();
        if let MembershipChange::Grant(options) = change {
            // Simulate withdrawing every recipient's grants. The grantor
            // must still be entitled to grant ADMIN without those paths.
            if options.admin == Some(true) && grantor != SUPERUSER {
                let mut remaining = old.clone();
                for &(_, member) in members {
                    remaining.retain(|&(m, _), _| m != member);
                    revoke_downstream(&mut remaining, member, true)?;
                    if member == SUPERUSER {
                        return Err(Error::CircularAdminGrant);
                    }
                }
                if !remaining
                    .values()
                    .any(|m| m.member == grantor && m.admin_option != 0)
                {
                    return Err(Error::CircularAdminGrant);
                }
            }
        }
        for &(member_name, member) in members {
            let key = (member, grantor);
            match change {
                MembershipChange::Grant(options) => {
                    let mut next = match rows.get(&key) {
                        Some(row) => row.clone(),
                        None => Membership {
                            oid: self.oid()?,
                            roleid: role.oid,
                            member,
                            grantor,
                            admin_option: 0,
                            inherit_option: read.require::<Role>(member)?.rolinherit,
                            set_option: 1,
                        },
                    };
                    if let Some(value) = options.inherit {
                        next.inherit_option = value.into();
                    }
                    if let Some(value) = options.set {
                        next.set_option = value.into();
                    }
                    if let Some(value) = options.admin {
                        next.admin_option = value.into();
                    }
                    if rows.get(&key) == Some(&next) {
                        notices.push(MembershipNotice::AlreadyGranted(format!(
                            r#"role "{member_name}" has already been granted membership in role "{name}" by role "{by}""#)));
                    }
                    rows.insert(key, next);
                }
                MembershipChange::Revoke { options, cascade } => {
                    let Some(row) = rows.get_mut(&key) else {
                        notices.push(MembershipNotice::NotGranted(format!(
                            r#"role "{member_name}" has not been granted membership in role "{name}" by role "{by}""#)));
                        continue;
                    };
                    if options.inherit.is_some() {
                        row.inherit_option = 0;
                    } else if options.set.is_some() {
                        row.set_option = 0;
                    } else {
                        let admin = row.admin_option != 0;
                        if options.admin.is_some() {
                            row.admin_option = 0;
                        } else {
                            rows.remove(&key);
                        }
                        if admin {
                            revoke_downstream(&mut rows, member, cascade)?;
                        }
                    }
                }
            }
        }
        changes.extend(old, rows);
        Ok(())
    }
}
