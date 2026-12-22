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

//! Privilege checks, grant paths and dependency updates share one ACL representation.
mod column;
pub use column::ColumnAccess;
mod defaults;
mod object;
mod scope;
pub use object::AclKind;
pub(crate) use object::AclRecord;

use super::*;
use sql_types::postgres::{
    acl::{AclItem, Privileges},
    decode_text_array, encode_text_array,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub enum SequenceAccess {
    Next,
    Current,
    Set,
    Select,
    Parameters,
}

impl SequenceAccess {
    fn allowed(self) -> Privileges {
        match self {
            Self::Next => Privileges::USAGE.union(Privileges::UPDATE),
            Self::Current => Privileges::USAGE.union(Privileges::SELECT),
            Self::Set => Privileges::UPDATE,
            Self::Select => Privileges::SELECT,
            Self::Parameters => Privileges::SEQUENCE,
        }
    }
}

#[derive(Clone, Copy)]
pub enum PrivilegeChange {
    Grant { with_option: bool },
    Revoke { option_only: bool, cascade: bool },
}

impl Class {
    fn all_privileges(&self) -> Privileges {
        if self.relkind == "S" {
            Privileges::SEQUENCE
        } else {
            Privileges::TABLE
        }
    }

    pub(crate) fn permission_denied(&self) -> Error {
        if self.relkind == "S" {
            return Error::SequencePermission(self.relname.clone());
        }
        let kind = if self.relkind == "v" { "view" } else { "table" };
        Error::RelationPermission(kind, self.relname.clone())
    }
}

#[derive(Clone)]
struct Acl {
    all: Privileges,
    owner: String,
    items: Vec<AclItem>,
}

impl Acl {
    fn initial(owner: String, kind: AclKind, public: Privileges) -> Self {
        let all = kind.modes();
        let mut items = Vec::new();
        if !public.is_empty() {
            items.push(AclItem {
                grantor: owner.clone(),
                grantee: String::new(),
                rights: public,
                options: Privileges::default(),
            });
        }
        items.push(AclItem {
            grantor: owner.clone(),
            grantee: owner.clone(),
            rights: all,
            options: Privileges::default(),
        });
        Self { all, owner, items }
    }

    fn load(read: Reader<'_>, row: &impl AclRecord) -> Result<Self, Error> {
        let owner = read.require::<Role>(row.acl_owner())?.rolname;
        let kind = row.kind()?;
        let Some(text) = row.acl() else {
            return Ok(Self::initial(owner, kind, row.public_rights()?));
        };
        Self::decode(owner, kind.modes(), text)
    }

    fn decode(owner: String, all: Privileges, text: &str) -> Result<Self, Error> {
        let items = decode_text_array(text)
            .ok_or(Error::InvalidCatalog)?
            .iter()
            .map(|s| s.parse().map_err(|_| Error::InvalidCatalog))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            owner,
            items,
            all,
        })
    }

    fn encode(&self) -> String {
        encode_text_array(self.items.iter().map(ToString::to_string))
    }

    fn merge(&mut self, item: AclItem) {
        if let Some(prev) = self
            .items
            .iter_mut()
            .find(|p| p.grantee == item.grantee && p.grantor == item.grantor)
        {
            prev.rights = prev.rights.union(item.rights);
            prev.options = prev.options.union(item.options);
        } else {
            self.items.push(item);
        }
    }

    fn roles(&self, read: Reader<'_>) -> Result<BTreeSet<Oid>, Error> {
        self.items
            .iter()
            .flat_map(|item| [&item.grantee, &item.grantor])
            .filter(|name| !name.is_empty() && **name != self.owner)
            .map(|name| read.role_id(name))
            .collect()
    }

    fn options(&self, actor: &str) -> Privileges {
        if actor == self.owner {
            return self.all;
        }
        self.items
            .iter()
            .filter(|item| item.grantee == actor)
            .fold(Privileges::default(), |rights, item| {
                rights.union(item.options)
            })
    }

    fn apply(
        &mut self,
        grantor: &str,
        grantee: &str,
        modes: Privileges,
        change: PrivilegeChange,
        parents: &[AclItem],
    ) -> Result<(), Error> {
        let entry = self
            .items
            .iter()
            .position(|item| item.grantee == grantee && item.grantor == grantor);
        match change {
            PrivilegeChange::Grant { with_option } => {
                if with_option && grantee.is_empty() {
                    return Err(Error::PublicGrantOption);
                }
                if with_option && grantor != self.owner {
                    // A grantor must still be able to delegate without any
                    // grant options derived from this grantee.
                    let independent = self.reachable(Some(grantee), parents);
                    let allowed = independent.get(grantor).copied().unwrap_or_default();
                    if !modes.without(allowed).is_empty() {
                        return Err(Error::CircularGrant);
                    }
                }
                let item = match entry {
                    Some(index) => &mut self.items[index],
                    None => {
                        self.items.push(AclItem {
                            grantee: grantee.to_owned(),
                            grantor: grantor.to_owned(),
                            rights: Privileges::default(),
                            options: Privileges::default(),
                        });
                        self.items.last_mut().unwrap()
                    }
                };
                item.rights = item.rights.union(modes);
                if with_option {
                    item.options = item.options.union(modes);
                }
            }
            PrivilegeChange::Revoke { option_only, .. } => {
                let Some(index) = entry else { return Ok(()) };
                let item = &mut self.items[index];
                item.options = item.options.without(modes);
                if !option_only {
                    item.rights = item.rights.without(modes);
                }
                if item.rights.is_empty() {
                    self.items.remove(index);
                }
            }
        }
        Ok(())
    }

    /// Keep grants reachable from the owner for each mode independently.
    /// An alternate grant path survives a revoke, a disconnected cycle does not.
    fn reachable(&self, exclude: Option<&str>, parents: &[AclItem]) -> BTreeMap<String, Privileges> {
        let mut reachable = BTreeMap::from([(self.owner.clone(), self.all)]);
        loop {
            let mut changed = false;
            for item in self.items.iter().chain(parents) {
                if exclude == Some(&item.grantee) {
                    continue;
                }
                let Some(&source) = reachable.get(&item.grantor) else {
                    continue;
                };
                let target = reachable.entry(item.grantee.clone()).or_default();
                let next = target.union(source.intersection(item.options));
                changed |= next != *target;
                *target = next;
            }
            if !changed {
                break;
            }
        }
        reachable
    }

    fn prune(&mut self, cascade: bool, parents: &[AclItem]) -> Result<(), Error> {
        let reachable = self.reachable(None, parents);
        for item in &mut self.items {
            let available = reachable.get(&item.grantor).copied().unwrap_or_default();
            let supported = item.rights.intersection(available);
            if supported != item.rights && !cascade {
                return Err(Error::DependentPrivileges);
            }
            item.rights = supported;
            item.options = item.options.intersection(supported);
        }
        self.items.retain(|item| !item.rights.is_empty());
        Ok(())
    }
}

impl Reader<'_> {
    pub(crate) fn relation_rights(self, class: &Class, actor: Oid) -> Result<Privileges, Error> {
        if (class.relacl.is_none() && class.relowner == actor)
            || (actor != Oid::INVALID && self.superuser(actor)?)
        {
            return Ok(class.all_privileges());
        }
        // Extended statistics can contain values sampled from private tables.
        let public = if class.oid < Oid(FIRST)
            && ![Role::DEF.oid, StatisticsData::DEF.oid].contains(&class.oid) {
            Privileges::SELECT
        } else {
            Privileges::default()
        };
        let inherited = if actor == Oid::INVALID {
            Vec::new()
        } else {
            self.inherited_roles(actor)?
        };
        let mut rights = Privileges::default();
        if class.relacl.is_none() {
            if inherited.contains(&class.relowner) {
                return Ok(class.all_privileges());
            }
            rights = public;
        } else {
            for item in Acl::load(self, class)?.items {
                if item.grantee.is_empty() || inherited.contains(&self.role_id(&item.grantee)?) {
                    rights = rights.union(item.rights);
                }
            }
        }
        if inherited.contains(&Role::READ_ALL_DATA) {
            rights = rights.union(Privileges::SELECT);
        }
        if class.oid >= Oid(FIRST) && inherited.contains(&Role::WRITE_ALL_DATA) {
            rights = rights
                .union(Privileges::INSERT)
                .union(Privileges::UPDATE)
                .union(Privileges::DELETE);
        }
        if inherited.contains(&Role::MAINTAIN) {
            rights = rights.union(Privileges::MAINTAIN);
        }
        Ok(rights.intersection(class.all_privileges()))
    }

    pub(crate) fn relation_options(self, class: &Class, actor: Oid) -> Result<Privileges, Error> {
        if actor == Oid::INVALID {
            return Ok(Privileges::default());
        }
        if self.superuser(actor)? || class.relowner == actor {
            return Ok(class.all_privileges());
        }
        let acl = Acl::load(self, class)?;
        let mut rights = Privileges::default();
        for role in self.inherited_roles(actor)? {
            rights = rights.union(acl.options(&self.require::<Role>(role)?.rolname));
        }
        Ok(rights)
    }

    pub(crate) fn require_privileges(
        self,
        class: &Class,
        actor: Oid,
        required: Privileges,
    ) -> Result<Privileges, Error> {
        let granted = self.relation_rights(class, actor)?;
        if !granted.contains(required) {
            return Err(class.permission_denied());
        }
        Ok(granted)
    }

    pub(crate) fn check_sequence(
        self,
        class: &Class,
        actor: Oid,
        access: SequenceAccess,
    ) -> Result<(), Error> {
        if self
            .relation_rights(class, actor)?
            .intersection(access.allowed())
            .is_empty()
        {
            return Err(Error::SequencePermission(class.relname.clone()));
        }
        Ok(())
    }

    pub(crate) fn acl_roles(self, row: &impl AclRecord) -> Result<BTreeSet<Oid>, Error> {
        if row.acl().is_none() {
            return Ok(BTreeSet::new());
        }
        Acl::load(self, row)?.roles(self)
    }

    pub(crate) fn acl_dependencies<T: AclRecord>(
        self,
        row: &T,
    ) -> Result<Vec<SharedDependency>, Error> {
        self.acl_edges(Oid(T::DEF.scope(self.db).0), ObjectAddress::whole(T::DEF.oid, row.key()))
    }

    fn acl_edges(self, db: Oid, object: ObjectAddress) -> Result<Vec<SharedDependency>, Error> {
        Ok(self
            .all::<SharedDependency>()?
            .into_iter()
            .filter(|edge| {
                edge.dbid == db
                    && edge.classid == object.class_id
                    && edge.objid == object.object_id
                    && edge.objsubid == i64::from(object.sub_id)
                    && edge.deptype == "a"
            })
            .collect())
    }
}

impl CatalogEdit<'_> {
    pub fn change_relation_privileges(
        &self,
        name: TableName<'_>,
        grantees: &[&str],
        requested: Option<Privileges>,
        columns: &[(&str, Privileges)],
        change: PrivilegeChange,
        explicit: bool,
    ) -> Result<Option<String>, Error> {
        let read = self.writer().read;
        let class = self
            .relation_target(read, name)?
            .ok_or(Error::TableNotFound)?;
        if explicit && class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        if !matches!(class.relkind.as_str(), "r" | "p" | "v" | "S") {
            return Err(Error::WrongObjectType);
        }
        let all = class.all_privileges();
        let requested = requested.unwrap_or(all);
        // ON [TABLE] can name a sequence. PostgreSQL warns and applies
        // only its valid bits, unlike the strict ON SEQUENCE form.
        let warning = (!explicit && class.relkind == "S" && !all.contains(requested))
            .then(|| class.relname.clone());
        let requested = if warning.is_some() {
            requested.intersection(all)
        } else {
            requested
        };
        class.kind()?.validate(requested)?;
        let class = self.lock_resolved(
            class,
            catalog_storage::ObjectLockMode::ShareRowExclusive,
            None,
        )?;
        if !columns.is_empty() && (class.relkind == "S" || class.oid < Oid(FIRST)) {
            return Err(Error::UnsupportedConstraint);
        }
        if !self.edit_relation_grants(&class, grantees, requested, columns, change)? {
            return Err(class.permission_denied());
        }
        Ok(warning)
    }

    /// DROP OWNED issues REVOKE ALL as the invoker. In particular a role
    /// cannot use it to remove another grantor's entry from the same ACL.
    fn apply_privileges(
        &self,
        class: &impl AclRecord,
        grantees: &[&str],
        requested: Privileges,
        change: PrivilegeChange,
    ) -> Result<bool, Error> {
        let writer = self.writer();
        let read = writer.read;
        let mut acl = Acl::load(read, class)?;
        if !self.edit_acl(&mut acl, None, grantees, requested, change)? {
            return Ok(false);
        }
        if !requested.is_empty() {
            writer.publish_acl(class, &acl)?;
        }
        Ok(true)
    }

    // Table grant options can authorize a column grant, never the reverse.
    // Keep parent entries out of the ACL being written.
    fn edit_acl(
        &self, acl: &mut Acl, parent: Option<&Acl>, grantees: &[&str],
        requested: Privileges, change: PrivilegeChange,
    ) -> Result<bool, Error> {
        let read = self.writer().read;
        let mut actor = acl.owner.clone();
        let mut modes = requested;
        if !self.superuser()? {
            modes = Privileges::default();
            for id in read.inherited_roles(self.actor)? {
                let name = read.require::<Role>(id)?.rolname;
                let inherited = parent.map(|p| p.options(&name)).unwrap_or_default();
                let available = acl.options(&name).union(inherited).intersection(requested);
                if available.count() > modes.count() {
                    actor = name;
                    modes = available;
                }
                if modes == requested {
                    break;
                }
            }
        }
        for &name in grantees {
            if !name.is_empty() {
                read.role_id(name)?;
            }
        }
        if requested.is_empty() {
            return Ok(true);
        }
        if modes.is_empty() {
            return Ok(false);
        }
        let parents = parent.map_or(&[][..], |p| p.items.as_slice());
        for &name in grantees {
            acl.apply(&actor, name, modes, change, parents)?;
        }
        if let PrivilegeChange::Revoke { cascade, .. } = change {
            acl.prune(cascade, parents)?;
        }
        Ok(true)
    }
}

impl Writer<'_> {
    fn publish_acl<T: AclRecord>(self, before: &T, acl: &Acl) -> Result<(), Error> {
        let mut next = before.clone();
        next.set_acl(acl.encode());
        if &next != before {
            self.sync_acl_roles(before, acl)?;
            self.change(Some(before), Some(&next))?;
        }
        Ok(())
    }

    /// Ownership changes move grantor and grantee references together.
    /// Combine grants that now have the same pair of roles.
    pub(super) fn transfer_acl<T: AclRecord>(self, before: &T, after: &mut T) -> Result<(), Error> {
        if before.acl().is_none() {
            return Ok(());
        }
        let mut acl = Acl::load(self.read, before)?;
        let owner = self.read.require::<Role>(after.acl_owner())?.rolname;
        Self::move_grants(&mut acl, owner);
        after.set_acl(acl.encode());
        self.sync_acl_roles(before, &acl)
    }

    fn move_grants(acl: &mut Acl, owner: String) {
        let old = std::mem::replace(&mut acl.owner, owner);
        for mut item in std::mem::take(&mut acl.items) {
            if item.grantor == old {
                item.grantor.clone_from(&acl.owner);
            }
            if item.grantee == old {
                item.grantee.clone_from(&acl.owner);
            }
            acl.merge(item);
        }
    }

    pub(super) fn remove_acl(self, row: &impl AclRecord) -> Result<(), Error> {
        if row.acl().is_some() {
            for edge in self.read.acl_dependencies(row)? {
                self.remove(&edge)?;
            }
        }
        Ok(())
    }

    fn sync_acl_roles<T: AclRecord>(self, class: &T, acl: &Acl) -> Result<(), Error> {
        self.sync_grant_edges(T::DEF.scope(self.read.db), ObjectAddress::whole(T::DEF.oid, class.key()),
            class.acl().is_some(), acl)
    }

    // Lock the tuple selected by the catalog scan. As in CatalogTupleUpdate,
    // a concurrent update/delete of that version is reported to the caller.
    pub(super) fn lock_acl_row<T: Record<Key = Oid>>(self, row: &T) -> Result<(), Error> {
        use catalog_storage::RowLockResult;
        let key = row_store::key(i64::from(row.key()));
        match self.tx.lock_row(T::DEF.tablet(self.read.db), &key, self.read.snapshot.version())? {
            RowLockResult::Locked => Ok(()),
            RowLockResult::Updated => Err(Error::TupleUpdated),
            RowLockResult::Deleted => Err(Error::TupleDeleted),
        }
    }

    fn sync_grant_edges(
        self, db: DatabaseId, object: ObjectAddress, had_acl: bool, acl: &Acl,
    ) -> Result<(), Error> {
        let mut roles = acl.roles(self.read)?;
        if had_acl {
            for edge in self.read.acl_edges(Oid(db.0), object)? {
                if !roles.remove(&edge.refobjid) {
                    self.remove(&edge)?;
                }
            }
        }
        // Shared grants share the database/role OID allocator. Using a
        // local OID here would collide across databases in pg_shdepend.
        let allocator = Writer {
            read: Reader { db, ..self.read },
            ..self
        };
        for role in roles {
            self.pin_role(role)?;
            self.insert(&SharedDependency {
                _key: (i64::from(db.0) << 32) | i64::from(allocator.oid()?),
                dbid: Oid(db.0),
                classid: object.class_id,
                objid: object.object_id,
                objsubid: i64::from(object.sub_id),
                refclassid: Role::DEF.oid,
                refobjid: role,
                deptype: "a".into(),
            })?;
        }
        Ok(())
    }
}
