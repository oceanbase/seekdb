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

use super::*;
use catalog_types::acl::{ACL_ID_PUBLIC, Acl};
use std::collections::{BTreeMap, BTreeSet};

fn ensure(valid: bool) -> Result<()> {
    valid.then_some(()).ok_or(Error::InvalidCatalog)
}

/// A null ACL is the default; otherwise PUBLIC or a known role must hold
/// every item and a known role must have granted it.
fn acl_references(acl: &Option<Acl>, role_oids: &BTreeSet<Oid>) -> bool {
    acl.as_ref().is_none_or(|acl| {
        acl.iter().all(|item| {
            (item.grantee == ACL_ID_PUBLIC || role_oids.contains(&item.grantee))
                && role_oids.contains(&item.grantor)
        })
    })
}

impl Reader<'_> {
    /// Shared-catalog checks. Returns every role OID for the local checks.
    pub(super) fn verify_ownership(self) -> Result<BTreeSet<Oid>> {
        let roles = self.all::<Role>()?;
        let role_oids: BTreeSet<Oid> = roles.iter().map(|role| role.oid).collect();
        ensure(
            roles
                .iter()
                .any(|role| role.oid == Oid(10) && role.rolname == "root" && role.rolsuper != 0),
        )?;
        for role in &roles {
            ensure(!role.rolname.is_empty() && role.rolconnlimit >= -1)?;
        }
        for membership in self.all::<Membership>()? {
            ensure(
                role_oids.contains(&membership.roleid)
                    && role_oids.contains(&membership.member)
                    && role_oids.contains(&membership.grantor),
            )?;
        }
        let mut owners = self.all::<SharedDependency>()?;
        for db in self.all::<Database>()? {
            ensure(role_oids.contains(&db.datdba) && db.datallowconn == 1)?;
            ensure(acl_references(&db.datacl, &role_oids))?;
            let slot = owners
                .iter()
                .position(|d| d._key == i64::from(db.oid))
                .ok_or(Error::InvalidCatalog)?;
            let edge = owners.swap_remove(slot);
            ensure(
                edge.dbid == Oid::INVALID
                    && edge.classid == Oid(1262)
                    && edge.objid == db.oid
                    && edge.refclassid == Oid(1260)
                    && edge.refobjid == db.datdba
                    && edge.deptype == "o",
            )?;
        }
        ensure(owners.is_empty())?;
        Ok(role_oids)
    }

    /// Every owner and ACL principal in this database is a known role.
    pub(super) fn verify_local_ownership(self, role_oids: &BTreeSet<Oid>) -> Result<()> {
        for namespace in self.all::<Namespace>()? {
            ensure(
                role_oids.contains(&namespace.nspowner)
                    && acl_references(&namespace.nspacl, role_oids),
            )?;
        }
        for class in self.all::<Class>()? {
            ensure(
                role_oids.contains(&class.relowner) && acl_references(&class.relacl, role_oids),
            )?;
        }
        for attribute in self.all::<Attribute>()? {
            ensure(acl_references(&attribute.attacl, role_oids))?;
        }
        for default_acl in self.all::<DefaultAcl>()? {
            ensure(
                role_oids.contains(&default_acl.defaclrole)
                    && acl_references(&Some(default_acl.defaclacl), role_oids),
            )?;
            // Namespace zero means "every schema".
            ensure(
                default_acl.defaclnamespace == Oid(0)
                    || self.get::<Namespace>(default_acl.defaclnamespace)?.is_some(),
            )?;
        }
        Ok(())
    }

    /// Consume complete edges, including subobject identity. Only the current
    /// single-column constraints require a unique owning column.
    pub(super) fn verify_dependencies(self, role_oids: &BTreeSet<Oid>) -> Result<()> {
        use DependencyKind::{Auto, Internal, Normal};
        use ObjectAddress as Address;
        let mut edges = BTreeSet::new();
        let mut constraint_columns = BTreeMap::new();
        for row in self.all::<Dependency>()? {
            let edge = row.edge()?;
            if edge.dependent.class_id == Constraint::DEF.oid && edge.kind == Auto {
                ensure(
                    constraint_columns
                        .insert(edge.dependent, edge.referenced)
                        .is_none(),
                )?;
            }
            ensure(edges.insert(edge))?;
        }
        let edge = |dependent, referenced, kind| DependencyEdge {
            dependent,
            referenced,
            kind,
        };
        let classes: BTreeMap<_, _> = self
            .all::<Class>()?
            .into_iter()
            .map(|c| (c.oid, c))
            .collect();
        let mut required = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        let mut primary = BTreeSet::new();
        let mut indexes = BTreeSet::new();
        let mut attributes = 0;
        let mut views = 0;
        let first = Oid(FIRST);
        for c in classes.values() {
            attributes += usize::try_from(c.relnatts)?;
            ensure(c.relhasrules == i64::from(c.relkind == "v"))?;
            if c.oid < first {
                ensure(TABLES.iter().any(|d| d.includes(c.oid)))?;
                continue;
            }
            ensure(
                role_oids.contains(&c.relowner)
                    && c.relisshared == 0
                    && c.relpersistence == "p"
                    && c.relispartition == 0,
            )?;
            if c.relkind == "i" {
                ensure(c.reltype == Oid::INVALID && c.relnatts == 1 && indexes.insert(c.oid))?;
                continue;
            }
            ensure(matches!(c.relkind.as_str(), "r" | "v") && c.reltype >= first)?;
            let relation = Address::relation(c.oid);
            ensure(edges.remove(&edge(relation, Address::namespace(c.relnamespace), Normal)))?;
            ensure(edges.remove(&edge(Address::type_definition(c.reltype), relation, Internal)))?;
            if c.relkind == "v" {
                views += 1;
                ensure(c.relfilenode.0 == 0 && c.relhasindex == 0)?;
                let (query, dependencies) = self.view_definition(c)?;
                for dependency in dependencies {
                    ensure(edges.remove(&dependency))?;
                }
                ensure(query.projection.len() == usize::try_from(c.relnatts)?)?;
                let attrs = self.attributes(c.oid)?;
                ensure(attrs.len() == query.projection.len())?;
                for (i, target) in query.projection.iter().enumerate() {
                    ensure(attrs[i] == Attribute::view_output(c.oid, i, target)?)?;
                }
                continue;
            }
            let table = self.open(c)?;
            let mut key_count = 0;
            for (i, column) in table
                .schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .enumerate()
            {
                let a = Attribute::new(c.oid, i + 1, column)?;
                ensure(self.require::<Attribute>(a._key)? == a)?;
                if a.attisdropped != 0 {
                    continue;
                }
                if a.attnotnull != 0 {
                    required.insert((c.oid, a.attnum));
                }
                if a.atthasdef != 0 {
                    defaults.insert((c.oid, a.attnum));
                }
                if a._key_position != 0 {
                    key_count += 1;
                    ensure(a._key_position == 1 && a.attnotnull == 1)?;
                    primary.insert((c.oid, a.attnum));
                }
            }
            ensure(
                key_count <= 1
                    && c.relhasindex
                        == i64::from(
                            key_count == 1
                                || !self.children::<IndexEntry>(Oid(2678), c.oid)?.is_empty(),
                        ),
            )?;
        }
        ensure(attributes == self.all::<Attribute>()?.len())?;
        ensure(views == self.all::<Rewrite>()?.len())?;
        let mut enum_members = 0;
        for ty in self.all::<TypeDefinition>()?.into_iter().filter(|t| t.oid >= first) {
            if ty.typtype == "c" {
                ensure(classes.get(&ty.typrelid).is_some_and(|c| c.row_type() == ty))?;
                continue;
            }
            ensure(edges.remove(&edge(
                Address::type_definition(ty.oid),
                Address::namespace(ty.typnamespace),
                Normal,
            )))?;
            let declaration = self.resolver().resolve_type(ty.oid, -1, ty.typcollation)?;
            if let Some(members) = declaration.enum_members() {
                enum_members += members.entries().len();
            }
        }
        ensure(enum_members == self.all::<EnumMember>()?.len())?;
        for d in self.all::<DefaultExpr>()? {
            ensure(
                defaults.remove(&(d.adrelid, d.adnum))
                    && edges.remove(&edge(
                        Address::default_expr(d.oid),
                        Address::column(d.adrelid, d.adnum)?,
                        Auto,
                    )),
            )?;
        }
        let mut owned = BTreeMap::new();
        for c in self.all::<Constraint>()? {
            let address = Address::constraint(c.oid);
            let column = constraint_columns
                .remove(&address)
                .ok_or(Error::InvalidCatalog)?;
            let rel = c.conrelid;
            let num = i64::from(column.sub_id);
            ensure(
                column == Address::column(rel, num)?
                    && edges.remove(&edge(address, column, Auto))
                    && classes
                        .get(&rel)
                        .is_some_and(|base| base.relnamespace == c.connamespace),
            )?;
            match c.contype.as_str() {
                "n" => ensure(c.conindid == Oid::INVALID && required.remove(&(rel, num)))?,
                "p" | "u" => ensure(owned.insert(c.conindid, (c, num)).is_none())?,
                _ => return Err(Error::InvalidCatalog),
            }
        }
        for entry in self.all::<IndexEntry>()? {
            let id = entry.indexrelid;
            if id < first {
                ensure(TABLES.iter().flat_map(|d| d.indexes).any(|i| i.oid == id))?;
                continue;
            }
            ensure(indexes.remove(&id))?;
            let idx = &classes[&id];
            let rel = entry.indrelid;
            let base = classes.get(&rel).ok_or(Error::InvalidCatalog)?;
            let num = entry
                .indkey
                .parse::<i64>()
                .map_err(|_| Error::InvalidCatalog)?;
            ensure(
                base.relkind == "r"
                    && base.oid >= first
                    && num > 0
                    && num <= base.relnatts
                    && idx.relnamespace == base.relnamespace
                    && entry.indisvalid == 1
                    && matches!(entry.indisunique, 0 | 1)
                    && matches!(entry.indisprimary, 0 | 1),
            )?;
            let mut attr = self.require::<Attribute>((i64::from(rel) << 16) | num)?;
            ensure(attr.attisdropped == 0 && attr._id == entry._column)?;
            attr.attrelid = id;
            attr.attnum = 1;
            attr._key = (i64::from(id) << 16) | 1;
            attr.atthasdef = 0;
            ensure(self.attributes(id)? == [attr])?;
            let clustered = entry.indisprimary != 0;
            if clustered {
                ensure(idx.relfilenode.0 == 0 && primary.remove(&(rel, num)))?;
            }
            let owner = if let Some((c, slot)) = owned.remove(&id) {
                ensure(
                    c.conrelid == rel
                        && slot == num
                        && c.conname == idx.relname
                        && (c.contype == "p") == clustered
                        && entry.indisunique == 1,
                )?;
                edge(Address::relation(id), Address::constraint(c.oid), Internal)
            } else {
                ensure(!clustered)?;
                edge(Address::relation(id), Address::column(rel, num)?, Auto)
            };
            ensure(edges.remove(&owner))?;
        }
        ensure(
            edges.is_empty()
                && owned.is_empty()
                && indexes.is_empty()
                && required.is_empty()
                && defaults.is_empty()
                && primary.is_empty(),
        )
    }
}

// Fault-injection builds check both directions of every user index after
// recovery. A production restart must not materialize all user keys.
#[cfg(any(test, feature = "catalog-test"))]
impl Reader<'_> {
    pub(super) fn verify_user_indexes(self, table: &Table) -> Result<()> {
        use crate::storage::Records;
        let records = |tablet| Records {
            snapshot: self.snapshot,
            tablet,
        };
        if table.indexes.is_empty() {
            return Ok(());
        }
        let descriptor = table.clone().into_descriptor()?;
        for index in &table.indexes {
            let mut keys = BTreeMap::new();
            records(table.tablet).range(&[], None, |key, row| -> Result<()> {
                if let Some(encoded) = descriptor
                    .codec()
                    .backfill_key(index.column, index.unique, key, row)
                    .map_err(|_| Error::InvalidCatalog)?
                {
                    ensure(keys.insert(encoded, key.to_vec()).is_none())?;
                }
                Ok(())
            })?;
            records(index.tablet).range(&[], None, |key, locator| {
                ensure(keys.remove(key).as_deref() == Some(locator))
            })?;
            ensure(keys.is_empty())?;
        }
        Ok(())
    }
}
