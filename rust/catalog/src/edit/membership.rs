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
        }
        Ok((queue, None))
    }

    fn reaches(self, member: Oid, role: Oid, path: Path) -> Result<bool, Error> {
        Ok(member == role
            || self
                .walk_roles(member, path, |edge| {
                    edge.roleid == role && path.follows(edge)
                })?
                .1
                .is_some())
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
            if self.reaches(row.roleid, row.member, Path::Member)? {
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
    // Like AddRoleMems/DelRoleMems, serialize changes to one granted role.
    // For a new edge, also protect the recipient's subtree against concurrent
    // extensions. Otherwise two grants to different targets can close a cycle
    // without either transaction seeing the other. Share conflicts with
    // ShareUpdateExclusive, but independent subtrees can still be edited.
    fn lock_memberships(self, targets: &BTreeSet<Oid>, recipients: BTreeSet<Oid>,
        mut acquire: impl FnMut(Oid, catalog_storage::ObjectLockMode) -> Result<(), Error>,
    ) -> Result<(), Error> {
        use catalog_storage::ObjectLockMode::{Share, ShareUpdateExclusive};
        let mut frontier = recipients;
        let mut locked = BTreeSet::new();
        for &id in targets.union(&frontier) {
            acquire(id, if targets.contains(&id) { ShareUpdateExclusive } else { Share })?;
            locked.insert(id);
        }
        while !frontier.is_empty() {
            // Read children only after their parent is locked. A concurrent
            // grant that finished during the wait can have added a new path.
            let snapshot = self.tx.view()?;
            let read = ClusterCatalog.shared(snapshot.as_ref());
            let mut next = BTreeSet::new();
            for id in frontier {
                for edge in read.children::<Membership>(Oid(2694), id)? {
                    if locked.insert(edge.member) {
                        next.insert(edge.member);
                    }
                }
            }
            for &id in &next {
                acquire(id, Share)?;
            }
            frontier = next;
        }
        Ok(())
    }

    pub(super) fn initial_members(
        self,
        role: &Role,
        admins: &[&str],
        members: &[&str],
        parents: &[&str],
    ) -> Result<(), Error> {
        let mut rows = Grants::new();
        for &name in admins.iter().chain(members) {
            let member = self.read.role_id(name)?;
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
        let parents = parents.iter().map(|name| self.read.role_id(name))
            .collect::<Result<BTreeSet<_>, _>>()?;
        // A newly created role with no parents cannot close a path.
        if parents.is_empty() {
            return self.save_grants(Grants::new(), rows);
        }
        let recipients = rows.values().map(|row| row.member).collect();
        self.lock_memberships(&parents, recipients, |id, mode| self.lock_role_object(id, mode))?;
        let snapshot = self.tx.view()?;
        let read = ClusterCatalog.shared(snapshot.as_ref());
        // A new cycle must run from a parent back to an initial member.
        for parent in parents {
            for row in rows.values() {
                if read.reaches(parent, row.member, Path::Member)? {
                    let member = self.read.require::<Role>(row.member)?;
                    return Err(Error::MembershipCycle(role.rolname.clone(), member.rolname));
                }
            }
            self.pin_role(parent)?;
            self.insert(&Membership {
                oid: self.oid()?,
                roleid: parent,
                member: role.oid,
                grantor: SUPERUSER,
                admin_option: 0,
                inherit_option: role.rolinherit,
                set_option: 1,
            })?;
        }
        self.save_grants(Grants::new(), rows)
    }

    pub(super) fn remove_membership(self, row: &Membership) -> Result<(), Error> {
        // Concurrent drops of the two endpoints may select the same grant.
        let key = row_store::key(i64::from(row.oid));
        match self.tx.lock_row(Membership::DEF.tablet(GLOBAL), &key, self.read.snapshot.version())? {
            catalog_storage::RowLockResult::Locked => {}
            catalog_storage::RowLockResult::Deleted => return Err(Error::TupleDeleted),
            catalog_storage::RowLockResult::Updated => return Err(Error::TupleUpdated),
        }
        if let Some(edge) = row.grant_dependency() {
            self.remove(&edge)?;
        }
        self.remove(row)
    }

    pub(super) fn revoke_memberships_by(self, grantors: &BTreeSet<Oid>) -> Result<(), Error> {
        // DROP OWNED deletes grant records by grantor, not a recursive
        // REVOKE of the admin option from each recipient.
        for &id in grantors {
            for row in self.read.children::<Membership>(Oid(6302), id)? {
                self.remove_membership(&row)?;
            }
        }
        Ok(())
    }

    fn pin_membership(self, row: &Membership) -> Result<(), Error> {
        for oid in BTreeSet::from([row.roleid, row.member, row.grantor]) {
            self.pin_role(oid)?;
        }
        Ok(())
    }

    fn save_grants(self, mut old: Grants, new: Grants) -> Result<(), Error> {
        for (key, row) in new {
            if let Some(before) = old.remove(&key) {
                if before != row {
                    self.pin_membership(&row)?;
                    self.change(Some(&before), Some(&row))?;
                }
            } else {
                self.pin_membership(&row)?;
                self.insert(&row)?;
                if let Some(edge) = row.grant_dependency() {
                    self.insert(&edge)?;
                }
            }
        }
        for row in old.values() {
            self.remove_membership(row)?;
        }
        Ok(())
    }
}

impl Reader<'_> {
    fn grantor(
        self,
        actor: Oid,
        role: &Role,
        explicit: Option<Oid>,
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
        let Some(id) = explicit else {
            return Ok(best);
        };
        let name = self.get::<Role>(id)?.ok_or(Error::RoleNotFound)?.rolname;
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

#[derive(Debug, thiserror::Error)]
#[error("membership changed during role lock acquisition")]
struct RetryRoleLocks;

impl ClusterEdit<'_> {
    fn lock_grant_target(
        &self,
        storage: &impl catalog_storage::SchemaChange,
        read: Reader<'_>,
        target: Oid,
        grantor: Oid,
        members: &[(&str, Oid)],
        granting: bool,
    ) -> Result<(Box<dyn View>, Grants), Error> {
        // Keep the ordered acquisition for new edges. Updating options or
        // repeating an existing grant does not extend the membership graph.
        let mut guarded = BTreeSet::new();
        if granting {
            guarded.extend(members.iter().map(|&(_, id)| id));
            for row in read.children::<Membership>(Oid(2694), target)? {
                if row.grantor == grantor {
                    guarded.remove(&row.member);
                }
            }
        }
        let writer = self.shared();
        // Only the first acquisition may sleep. On contention unwind this
        // attempt, then wait for that exact OID with no new guard held.
        let mut first = (target, catalog_storage::ObjectLockMode::ShareUpdateExclusive);
        loop {
            // Roll back only this target's locks before retrying. Earlier
            // targets and the OIDs selected by GrantRole stay bound.
            let attempt = storage.with_savepoint(|| {
                let mut blocked = None;
                writer.lock_role_object(first.0, first.1)?;
                let locks = writer.lock_memberships(&BTreeSet::from([target]), guarded.clone(), |id, mode| {
                    let lock = catalog_storage::LockObject {
                        kind: catalog_storage::ObjectLockKind::Role, id: GLOBAL.lock_key(id)?,
                    };
                    match storage.lock(lock, mode, true) {
                        Err(e) if e.find::<error::transaction::Failure>() == Some(&error::transaction::Failure::Conflict) => {
                            blocked = Some((id, mode));
                            Err(e.into())
                        }
                        r => Ok(r?),
                    }
                });
                if let Some(next) = blocked {
                    first = next;
                    return Err(RetryRoleLocks.into());
                }
                locks?;
                let snapshot = self.tx.view()?;
                let old: Grants = self.catalog.shared(snapshot.as_ref())
                    .children::<Membership>(Oid(2694), target)?.into_iter()
                    .map(|row| ((row.member, row.grantor), row)).collect();
                if granting {
                    let count = guarded.len();
                    guarded.extend(members.iter().filter_map(|&(_, member)|
                        (!old.contains_key(&(member, grantor))).then_some(member)));
                    if guarded.len() != count {
                        return Err(RetryRoleLocks.into());
                    }
                }
                Ok((snapshot, old))
            });
            match attempt {
                Err(e) if e.is::<RetryRoleLocks>() => continue,
                result => return result.map_err(Error::from),
            }
        }
    }
}

impl ClusterCatalog {
    pub fn change_memberships(
        &self,
        storage: &impl catalog_storage::SchemaChange,
        actor: Oid,
        roles: &[&str],
        members: &[&str],
        change: MembershipChange,
        explicit: Option<&str>,
        group: bool,
    ) -> Result<Vec<MembershipNotice>, Error> {
        let initial = storage.view()?;
        let edit = self.edit(storage, initial.as_ref());
        let writer = edit.shared();
        let read = writer.read;
        let mut notices = Vec::new();
        let mut targets = BTreeSet::new();
        // GrantRole binds the grantor and grantees once, but resolves each
        // granted role only when it reaches that target.
        let explicit = explicit.map(|name| read.role_id(name)).transpose()?;
        let members = members
            .iter()
            .map(|&name| Ok((name, read.role_id(name)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        for &name in roles {
            let snapshot = storage.view()?;
            let read = self.shared(snapshot.as_ref());
            let role = read.require::<Role>(read.role_id(name)?)?;
            if !targets.insert(role.oid) {
                continue;
            }
            let granting = matches!(change, MembershipChange::Grant(_));
            let grantor = read.grantor(actor, &role, explicit, granting, group)?;
            let (snapshot, old) = edit.lock_grant_target(storage, read, role.oid, grantor, &members, granting)?;
            let current = self.edit(storage, snapshot.as_ref());
            let writer = current.shared();
            let read = writer.read;
            let role = read.get::<Role>(role.oid)?.ok_or(Error::RoleNotFound)?;
            for &(name, id) in &members {
                if read.get::<Role>(id)?.is_none() {
                    return Err(Error::MissingMember("role", name.into()));
                }
            }
            let by = read.get::<Role>(grantor)?.ok_or(Error::RoleNotFound)?.rolname;
            let mut rows = old.clone();
            if let MembershipChange::Grant(options) = change {
                for &(member_name, member) in &members {
                    if read.reaches(role.oid, member, Path::Member)? {
                        return Err(Error::MembershipCycle(name.into(), member_name.into()));
                    }
                }
                // Simulate withdrawing every recipient's grants. The grantor
                // must still be entitled to grant ADMIN without those paths.
                if options.admin == Some(true) && grantor != SUPERUSER {
                    let mut remaining = old.clone();
                    for &(_, member) in &members {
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
            for &(member_name, member) in &members {
                let key = (member, grantor);
                match change {
                    MembershipChange::Grant(options) => {
                        let mut next = match rows.get(&key) {
                            Some(row) => row.clone(),
                            None => Membership {
                                oid: writer.oid()?,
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
            writer.save_grants(old, rows)?;
        }
        Ok(notices)
    }
}
