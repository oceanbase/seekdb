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

//! Column ACLs are grants on subobjects of pg_class. Their empty default
//! adds nothing to the rights already held on the table.
use super::*;

impl Attribute {
    // pg_shdepend can refer to grants on system columns. Keep ordinary
    // dependency addresses restricted to user columns.
    fn grant_address(&self) -> Result<ObjectAddress, Error> {
        if Self::is_system_number(self.attnum) {
            return Ok(ObjectAddress {
                sub_id: self.attnum.try_into()?,
                ..ObjectAddress::relation(self.attrelid)
            });
        }
        ObjectAddress::column(self.attrelid, self.attnum)
    }
}

impl Acl {
    fn column(owner: String, attr: &Attribute) -> Result<Self, Error> {
        match &attr.attacl {
            Some(text) => Self::decode(owner, Privileges::COLUMN, text),
            None => Ok(Self {
                owner,
                all: Privileges::COLUMN,
                items: Vec::new(),
            }),
        }
    }
}

/// Effective permissions for a single statement and role. Full table
/// privileges do not require scanning or materializing column grants.
#[derive(Clone)]
pub struct ColumnAccess {
    table: Privileges,
    any_user_column: Privileges,
    columns: BTreeMap<u64, Privileges>,
    kind: &'static str,
    name: String,
}

impl ColumnAccess {
    pub fn allows(&self, id: u64, right: Privileges) -> bool {
        self.table
            .union(self.columns.get(&id).copied().unwrap_or_default())
            .contains(right)
    }

    /// A scan without explicit references needs SELECT on a user column.
    pub fn require_select(&self, id: Option<u64>) -> Result<(), Error> {
        match id {
            Some(id) => self.require(id, Privileges::SELECT),
            None if self.any_user_column.contains(Privileges::SELECT) => Ok(()),
            None => Err(Error::RelationPermission(self.kind, self.name.clone())),
        }
    }

    pub fn require(&self, id: u64, right: Privileges) -> Result<(), Error> {
        if self.allows(id, right) {
            Ok(())
        } else {
            Err(Error::RelationPermission(self.kind, self.name.clone()))
        }
    }

    /// The write binder uses destination IDs, but the caller names view columns.
    pub fn project(&mut self, ids: impl Iterator<Item = u64>) {
        let fields = std::mem::take(&mut self.columns);
        for (i, id) in ids.enumerate() {
            let modes = fields.get(&(i as u64 + 1)).copied().unwrap_or_default();
            self.columns
                .entry(id)
                .and_modify(|p| *p = p.intersection(modes))
                .or_insert(modes);
        }
    }
}

impl Reader<'_> {
    pub(crate) fn column_access(
        self,
        class: &Class,
        actor: Oid,
        mode: Privileges,
        check_reads: bool,
    ) -> Result<Option<ColumnAccess>, Error> {
        let access = self.column_grants(class, actor, mode, check_reads)?;
        if let Some(grants) = &access {
            // System-only SELECT grants can satisfy an explicit reference.
            // DEFAULT VALUES requires INSERT on at least one user column.
            if !grants.any_user_column.contains(mode)
                && !(mode == Privileges::SELECT && grants.columns.values().any(|p| p.contains(mode)))
            {
                return Err(class.permission_denied());
            }
        }
        Ok(access)
    }

    pub(crate) fn column_grants(
        self,
        class: &Class,
        actor: Oid,
        mode: Privileges,
        check_reads: bool,
    ) -> Result<Option<ColumnAccess>, Error> {
        let table = self.relation_rights(class, actor)?;
        if table.contains(mode) && (!check_reads || table.contains(Privileges::SELECT)) {
            return Ok(None);
        }
        let mut columns = BTreeMap::new();
        let mut any = table;
        if matches!(class.relkind.as_str(), "r" | "p" | "v") && class.oid >= Oid(FIRST) {
            let mut roles: Option<Vec<Oid>> = None;
            for attr in self.all_attributes(class.oid)? {
                if attr.attisdropped != 0 || attr.attacl.is_none() {
                    continue;
                }
                let inherited = match &roles {
                    Some(ids) => ids,
                    None => roles.insert(self.inherited_roles(actor)?),
                };
                let (rights, _) = self.attribute_grants(&attr, inherited)?;
                let id = if attr.attnum == i64::from(crate::ROWID_ATTRIBUTE) {
                    crate::ROWID_COLUMN
                } else if attr.attnum < 0 {
                    attr.attnum as u64
                } else {
                    any = any.union(rights);
                    attr._id.try_into()?
                };
                columns.insert(id, rights);
            }
        }
        let kind = if class.relkind == "v" {
            "view"
        } else {
            "table"
        };
        Ok(Some(ColumnAccess {
            table,
            any_user_column: any,
            columns,
            kind,
            name: class.relname.clone(),
        }))
    }

    fn attribute_grants(
        self,
        attr: &Attribute,
        inherited: &[Oid],
    ) -> Result<(Privileges, Privileges), Error> {
        let mut rights = Privileges::default();
        let mut options = Privileges::default();
        for item in Acl::column(String::new(), attr)?.items {
            if item.grantee.is_empty() || inherited.contains(&self.role_id(&item.grantee)?) {
                rights = rights.union(item.rights);
                options = options.union(item.options);
            }
        }
        Ok((rights, options))
    }

    pub(crate) fn has_column_grant(
        self,
        class: &Class,
        column: Option<crate::AttributeColumn<'_>>,
        role: Oid,
        modes: Privileges,
        options: Privileges,
    ) -> Result<Option<bool>, Error> {
        use crate::AttributeColumn;
        let attrs = self.all_attributes(class.oid)?;
        let candidates = match column {
            Some(key) => {
                let attr = match key {
                    AttributeColumn::Name(name) => {
                        Some(attrs.iter().find(|a| a.attname == name).ok_or_else(|| {
                            Error::UnknownAttribute(name.into(), class.relname.clone())
                        })?)
                    }
                    AttributeColumn::Number(n) => attrs.iter().find(|a| a.attnum == i64::from(n)),
                };
                let Some(attr) = attr.filter(|a| a.attisdropped == 0) else {
                    return Ok(None);
                };
                std::slice::from_ref(attr)
            }
            None => &attrs[..],
        };
        if !self
            .relation_rights(class, role)?
            .intersection(modes)
            .is_empty()
            || (!options.is_empty()
                && !self
                    .relation_options(class, role)?
                    .intersection(options)
                    .is_empty())
        {
            return Ok(Some(true));
        }
        let inherited = if role == Oid::INVALID {
            Vec::new()
        } else {
            self.inherited_roles(role)?
        };
        for attr in candidates
            .iter()
            .filter(|a| column.is_some() || a.attnum > 0)
            .filter(|a| a.attisdropped == 0 && a.attacl.is_some())
        {
            let (rights, grantable) = self.attribute_grants(attr, &inherited)?;
            if !rights.intersection(modes).is_empty() || !grantable.intersection(options).is_empty()
            {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    pub(crate) fn column_acl_roles(
        self,
        class: &Class,
        attr: &Attribute,
    ) -> Result<BTreeSet<Oid>, Error> {
        let owner = self.require::<Role>(class.relowner)?.rolname;
        Acl::column(owner, attr)?.roles(self)
    }

    pub(crate) fn verify_column_grants(self, class: &Class, attr: &Attribute) -> Result<(), Error> {
        if attr.attacl.is_none() {
            return Ok(());
        }
        if attr.attisdropped != 0 {
            return Err(Error::InvalidCatalog);
        }
        let mut roles = self.column_acl_roles(class, attr)?;
        let address = attr.grant_address()?;
        for edge in self.acl_edges(Oid(self.db.0), address)? {
            if !roles.remove(&edge.refobjid) {
                return Err(Error::InvalidCatalog);
            }
        }
        if !roles.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub(super) fn edit_relation_grants(
        &self,
        class: &Class,
        grantees: &[&str],
        modes: Privileges,
        columns: &[(&str, Privileges)],
        change: PrivilegeChange,
        scope: GrantScope,
    ) -> Result<Vec<GrantWarning>, Error> {
        let writer = self.writer();
        let read = writer.read;
        let mut table = Acl::load(read, class)?;
        let mut warnings = Vec::new();
        let grantor = change.grantor().unwrap_or(self.actor);
        let mut report = |column: Option<&Attribute>, requested: Privileges, applied: Privileges| -> Result<(), Error> {
            if scope == GrantScope::DropOwned || applied == requested {
                return Ok(());
            }
            // Having any privilege permits a warning instead of an error.
            if applied.is_empty() {
                let any = match column {
                    None => !read.relation_rights(class, grantor)?.is_empty()
                        || !read.relation_options(class, grantor)?.is_empty(),
                    Some(attr) => read.has_column_grant(class,
                        Some(crate::AttributeColumn::Number(attr.attnum as i16)), grantor,
                        Privileges::COLUMN, Privileges::COLUMN)? == Some(true),
                };
                if !any {
                    return Err(class.permission_denied());
                }
            }
            if applied.is_empty() || scope == GrantScope::Listed {
                warnings.push(GrantWarning::Restricted {
                    relation: class.relname.clone(),
                    column: column.map(|attr| {
                        if attr.attnum == i64::from(crate::ROWID_ATTRIBUTE) {
                            "ctid".to_owned()
                        } else {
                            attr.attname.clone()
                        }
                    }),
                    empty: applied.is_empty(),
                });
            }
            Ok(())
        };
        let applied = self.edit_acl(&mut table, None, grantees, modes, change)?;
        report(None, modes, applied)?;
        if !applied.is_empty() {
            writer.publish_acl(class, &table)?;
        }
        // A table REVOKE also removes explicit grants on its columns.
        let revoke = if matches!(change, PrivilegeChange::Revoke { .. }) {
            modes.intersection(Privileges::COLUMN)
        } else {
            Privileges::default()
        };
        if columns.is_empty() && revoke.is_empty() {
            return Ok(warnings);
        }
        let mut attrs = read.all_attributes(class.oid)?;
        attrs.sort_unstable_by_key(|a| a.attnum);
        let mut requested = BTreeMap::<i64, Privileges>::new();
        for &(name, rights) in columns {
            AclKind::validate_for("column", Privileges::COLUMN, rights)?;
            let attr = attrs
                .iter()
                .find(|a| a.attname == name && a.attisdropped == 0)
                .ok_or_else(|| Error::UnknownAttribute(name.into(), class.relname.clone()))?;
            let entry = requested.entry(attr.attnum).or_default();
            *entry = entry.union(rights);
        }
        // Select the grantor using the original authority, even when the
        // same command changes both the table and its columns.
        let original = Acl::load(read, class)?;
        for attr in attrs {
            let mut rights = requested.get(&attr.attnum).copied().unwrap_or_default();
            if attr.attisdropped != 0 {
                continue;
            }
            if attr.attacl.is_some() || !applied.contains(revoke) {
                rights = rights.union(revoke);
            }
            if rights.is_empty() {
                continue;
            }
            let mut acl = Acl::column(original.owner.clone(), &attr)?;
            let granted = self.edit_acl(&mut acl, Some(&original), grantees, rights, change)?;
            report(Some(&attr), rights, granted)?;
            if !granted.is_empty() {
                writer.publish_column_acl(&attr, &acl)?;
            }
        }
        Ok(warnings)
    }
}

impl Writer<'_> {
    fn publish_column_acl(self, before: &Attribute, acl: &Acl) -> Result<(), Error> {
        let text = (!acl.items.is_empty()).then(|| acl.encode());
        if text == before.attacl {
            return Ok(());
        }
        let address = before.grant_address()?;
        self.sync_grant_edges(self.read.db, address, before.attacl.is_some(), acl)?;
        let mut next = before.clone();
        next.attacl = text;
        self.change(Some(before), Some(&next))
    }

    pub(in crate::edit) fn remove_column_acl(self, attr: &Attribute) -> Result<(), Error> {
        if attr.attacl.is_some() {
            let object = attr.grant_address()?;
            for edge in self.read.acl_edges(Oid(self.read.db.0), object)? {
                self.remove(&edge)?;
            }
        }
        Ok(())
    }

    pub(in crate::edit) fn transfer_column_grants(
        self,
        class: &Class,
        owner: Oid,
    ) -> Result<(), Error> {
        for attr in self.read.all_attributes(class.oid)? {
            if attr.attacl.is_some() {
                let mut acl =
                    Acl::column(self.read.require::<Role>(class.relowner)?.rolname, &attr)?;
                Self::move_grants(&mut acl, self.read.require::<Role>(owner)?.rolname);
                self.publish_column_acl(&attr, &acl)?;
            }
        }
        Ok(())
    }
}
