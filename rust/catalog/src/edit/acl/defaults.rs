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

//! Global defaults replace the built-in ACL. Schema defaults add grants
//! to that baseline, and apply only when a new object is inserted.

use super::*;

impl AclKind {
    fn code(self) -> Result<&'static str, Error> {
        Ok(match self {
            Self::Table => "r",
            Self::Sequence => "S",
            Self::Schema => "n",
            Self::Function => "f",
            Self::Type => "T",
            Self::LargeObject => "L",
            Self::Database | Self::Language => return Err(Error::InvalidCatalog),
        })
    }

    pub(crate) fn from_code(kind: &str) -> Result<Self, Error> {
        Ok(match kind {
            "r" => Self::Table,
            "S" => Self::Sequence,
            "n" => Self::Schema,
            "f" => Self::Function,
            "T" => Self::Type,
            "L" => Self::LargeObject,
            _ => return Err(Error::InvalidCatalog),
        })
    }

    pub(crate) fn plural(self) -> &'static str {
        match self {
            Self::Table => "relations",
            Self::Sequence => "sequences",
            Self::Schema => "schemas",
            Self::Function => "functions",
            Self::Type => "types",
            Self::LargeObject => "large objects",
            Self::Database => "databases",
            Self::Language => "languages",
        }
    }
}

impl OwnedRecord for DefaultAcl {
    fn owner(&self) -> Option<Oid> {
        Some(self.defaclrole)
    }
}

impl Acl {
    // The initial ACL has at most two distinct entries (owner and PUBLIC).
    // Revoking and restoring a right can reorder them. Compare complete
    // entries without changing the display order of a non-default ACL.
    fn matches_initial(&self, initial: &Self) -> bool {
        self.items.len() == initial.items.len()
            && initial.items.iter().all(|item| self.items.contains(item))
    }
}

impl Reader<'_> {
    fn default_acl(
        self,
        owner: Oid,
        schema: Oid,
        kind: AclKind,
    ) -> Result<Option<DefaultAcl>, Error> {
        self.lookup(Oid(827), &default_acl_key(owner, schema, kind.code()?))
    }

    fn initial_acl(self, owner: Oid, kind: AclKind, schema: Oid) -> Result<Acl, Error> {
        let mut acl = Acl::initial(self.require::<Role>(owner)?.rolname, kind, kind.public());
        if schema != Oid::INVALID {
            acl.items.clear();
        }
        Ok(acl)
    }
}

impl CatalogEdit<'_> {
    fn default_acl_targets(
        &self, owners: &[&str], schemas: &[&str], kind: AclKind,
    ) -> Result<(BTreeSet<Oid>, BTreeSet<Oid>), Error> {
        let read = self.writer().read;
        let mut roles = BTreeSet::new();
        for &owner in owners {
            let id = read.role_id(owner)?;
            if !read.role_privilege(self.actor, id, "USAGE")? {
                return Err(Error::PermissionDenied("change default privileges"));
            }
            roles.insert(id);
        }
        if roles.is_empty() {
            roles.insert(self.actor);
        }
        let mut namespaces = BTreeSet::new();
        for &schema in schemas {
            let ns = read.acl_object(AclKind::Schema, schema)?;
            self.lock_record(
                &read.require::<Namespace>(ns)?,
                catalog_storage::ObjectLockKind::Namespace,
                catalog_storage::ObjectLockMode::AccessShare,
            )?;
            namespaces.insert(ns);
        }
        if matches!(kind, AclKind::Schema | AclKind::LargeObject) && !schemas.is_empty() {
            return Err(Error::DefaultScope(kind.plural().to_ascii_uppercase()));
        }
        if namespaces.is_empty() {
            namespaces.insert(Oid::INVALID);
        }
        Ok((roles, namespaces))
    }

    pub fn lock_default_acls(&self, owners: &[&str], schemas: &[&str], kind: AclKind) -> Result<(), Error> {
        let writer = self.writer();
        let (roles, namespaces) = self.default_acl_targets(owners, schemas, kind)?;
        for role in roles {
            for &ns in &namespaces {
                if let Some(row) = writer.read.default_acl(role, ns, kind)? {
                    writer.lock_catalog_row(DefaultAcl::DEF.tablet(writer.read.db), row.oid)?;
                }
            }
        }
        Ok(())
    }

    pub fn alter_default_privileges(
        &self,
        owners: &[&str],
        schemas: &[&str],
        kind: AclKind,
        grantees: &[&str],
        requested: Option<Privileges>,
        change: PrivilegeChange,
    ) -> Result<(), Error> {
        let w = self.writer();
        let read = w.read;
        let rights = requested.unwrap_or_else(|| kind.modes());
        kind.validate(rights)?;
        let (roles, namespaces) = self.default_acl_targets(owners, schemas, kind)?;
        for &name in grantees {
            if !name.is_empty() {
                read.role_id(name)?;
            }
        }
        for id in roles {
            for &ns in &namespaces {
                let old = read.default_acl(id, ns, kind)?;
                w.update_default(old.as_ref(), id, ns, kind, grantees, rights, change)?;
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn revoke_default(self, row: &DefaultAcl, roles: &[&str]) -> Result<(), Error> {
        let kind = row.kind()?;
        self.update_default(
            Some(row),
            row.defaclrole,
            row.defaclnamespace,
            kind,
            roles,
            kind.modes(),
            PrivilegeChange::Revoke {
                grantor: None,
                option_only: false,
                cascade: true,
            },
        )
    }

    fn update_default(
        self,
        old: Option<&DefaultAcl>,
        owner: Oid,
        namespace: Oid,
        kind: AclKind,
        grantees: &[&str],
        rights: Privileges,
        change: PrivilegeChange,
    ) -> Result<(), Error> {
        if let Some(row) = old {
            self.lock_catalog_row(DefaultAcl::DEF.tablet(self.read.db), row.oid)?;
        }
        let initial = self.read.initial_acl(owner, kind, namespace)?;
        let mut acl = match old {
            Some(row) => Acl::load(self.read, row)?,
            None => initial.clone(),
        };
        for &grantee in grantees {
            acl.apply(&initial.owner, grantee, rights, change, &[])?;
        }
        if let PrivilegeChange::Revoke { cascade, .. } = change {
            acl.prune(cascade, &[])?;
        }
        if acl.matches_initial(&initial) {
            if let Some(row) = old {
                self.remove_object(ObjectAddress::whole(DefaultAcl::DEF.oid, row.oid))?;
            }
            return Ok(());
        }
        let next = DefaultAcl {
            oid: match old {
                Some(row) => row.oid,
                None => self.oid()?,
            },
            defaclrole: owner,
            defaclnamespace: namespace,
            defaclobjtype: kind.code()?.into(),
            defaclacl: Some(acl.encode()),
        };
        if old == Some(&next) {
            return Ok(());
        }
        self.change_owned(old, Some(&next))?;
        self.sync_acl_roles(old.unwrap_or(&next), &acl)?;
        if old.is_none() && namespace != Oid::INVALID {
            self.record_dependency(
                ObjectAddress::whole(DefaultAcl::DEF.oid, next.oid),
                ObjectAddress::namespace(namespace),
                DependencyKind::Auto,
            )?;
        }
        Ok(())
    }

    pub(in crate::edit) fn insert_with_defaults<T: OwnedRecord + AclRecord>(
        self,
        row: &T,
        namespace: Oid,
    ) -> Result<(), Error> {
        let owner = row.acl_owner();
        let kind = row.kind()?;
        let global = self.read.default_acl(owner, Oid::INVALID, kind)?;
        let local = if namespace != Oid::INVALID {
            self.read.default_acl(owner, namespace, kind)?
        } else {
            None
        };
        if global.is_none() && local.is_none() {
            return self.change_owned(None, Some(row));
        }
        let initial = self.read.initial_acl(owner, kind, Oid::INVALID)?;
        let mut acl = match global {
            Some(default) => Acl::load(self.read, &default)?,
            None => initial.clone(),
        };
        if let Some(default) = local {
            for item in Acl::load(self.read, &default)?.items {
                acl.merge(item);
            }
        }
        if acl.matches_initial(&initial) {
            return self.change_owned(None, Some(row));
        }
        let mut next = row.clone();
        next.set_acl(acl.encode());
        self.change_owned(None, Some(&next))?;
        self.sync_acl_roles(row, &acl)
    }
}
