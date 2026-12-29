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

//! Declared scalar types have a pg_type identity and no owning pg_class row. Protect
//! their use by columns with a type lock independent of relation locks.
use super::*;
use catalog_storage::ObjectLockMode;
use sql_types::SqlType;

impl TypeDefinition {
    pub(crate) fn is_declared_scalar(&self) -> bool {
        matches!(self.typtype.as_str(), "e" | "d" | "r") || self.is_base_definition()
    }

    pub(crate) fn enumeration(oid: Oid, name: &str, ns: Oid) -> Self {
        Self {
            oid,
            typname: name.into(),
            typnamespace: ns,
            typtype: "e".into(),
            typcategory: "E".into(),
            typlen: 4,
            typrelid: Oid::INVALID,
            typcollation: Oid::INVALID,
            typisdefined: 1, typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typmodin: Oid::INVALID, typmodout: Oid::INVALID,
            typstorage: "p".into(),
            typalign: "i".into(),
            typdelim: ",".into(),
            typispreferred: 0,
            typelem: Oid::INVALID,
            typarray: Oid::INVALID,
            typnotnull: 0,
            typbasetype: Oid::INVALID,
            typowner: Oid(10), typdefault: None, typdefaultbin: None, typacl: None,
            typtypmod: -1,
        }
    }

    pub(crate) fn domain(&self, oid: Oid, name: &str, ns: Oid, modifier: i64) -> Self {
        Self {
            oid,
            typname: name.into(),
            typnamespace: ns,
            typtype: "d".into(),
            typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typbasetype: self.oid,
            typrelid: Oid::INVALID,
            typacl: None,
            typdefault: None,
            typdefaultbin: None,
            typtypmod: modifier,
            typispreferred: 0,
            typelem: Oid::INVALID,
            typarray: Oid::INVALID,
            ..self.clone()
        }
    }
}

impl Reader<'_> {
    /// Keep each domain OID in pg_type. Storage uses the final concrete
    /// declaration, while checks retain the OID of the domain defining them.
    pub(crate) fn domain_chain(self, mut row: TypeDefinition) -> Result<Vec<TypeDefinition>, Error> {
        let mut chain = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        while row.typtype == "d" {
            if !seen.insert(row.oid) {
                return Err(Error::InvalidCatalog);
            }
            let parent = self.require::<TypeDefinition>(row.typbasetype)?;
            if parent.typtype == "d" && row.typtypmod != -1 {
                return Err(Error::InvalidCatalog);
            }
            chain.push(row);
            row = parent;
        }
        if chain.is_empty() || !matches!(row.typtype.as_str(), "b" | "c" | "e" | "r" | "m") {
            return Err(Error::InvalidCatalog);
        }
        Ok(chain)
    }

    /// Follow declared base links only. An expression referencing another
    /// domain establishes a dependency, but does not inherit its checks.
    pub(super) fn domain_users(self, oid: Oid) -> Result<Vec<Dependency>, Error> {
        let mut pending = vec![oid];
        let mut seen = std::collections::BTreeSet::new();
        let mut users = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                return Err(Error::InvalidCatalog);
            }
            for dep in self.incoming(ObjectAddress::row_type(id))? {
                if dep.deptype == "i" && dep.classid == TypeDefinition::DEF.oid {
                    let child = self.require::<TypeDefinition>(dep.objid)?;
                    if child.typelem == id {
                        users.push(dep);
                    }
                    continue;
                }
                if dep.deptype != "n" { continue; }
                if dep.classid == TypeDefinition::DEF.oid {
                    let child = self.require::<TypeDefinition>(dep.objid)?;
                    if child.typtype == "d" && child.typbasetype == id {
                        pending.push(child.oid);
                        continue;
                    }
                }
                users.push(dep);
            }
        }
        Ok(users)
    }

    pub(crate) fn domain_check(self, c: &Constraint) -> Result<query::Expr, Error> {
        self.domain_check_definition(c).map(|(expr, _)| expr)
    }

    pub(crate) fn domain_check_definition(self, c: &Constraint) -> Result<(query::Expr, query::codec::References), Error> {
        let resolver = self.resolver();
        let base = resolver.domain_type(c.contypid)?.ok_or(Error::InvalidCatalog)?.base_type().clone();
        let bytes = c.conbin.as_deref().ok_or(Error::InvalidCatalog)?.as_bytes();
        query::codec::decode_domain_check(bytes, base.clone(), &resolver).map_err(|_| Error::InvalidCatalog)
    }
}

impl Writer<'_> {
    // Both inherited defaults and CHECK programs are compiled into table
    // descriptors. The domain owns the expression, not the column.
    pub(super) fn invalidate_domain_users(self, oid: Oid) -> Result<(), Error> {
        for dep in self.read.domain_users(oid)? {
            if dep.classid == Class::DEF.oid && dep.objsubid > 0 {
                self.invalidate_relation(dep.objid)?;
            } else if dep.classid == TypeDefinition::DEF.oid {
                let ty = self.read.require::<TypeDefinition>(dep.objid)?;
                if ty.typelem == dep.refobjid || ty.typtype == "r" {
                    for user in self.read.incoming(ObjectAddress::row_type(ty.oid))? {
                        if user.classid == Class::DEF.oid && user.objsubid > 0 {
                            self.invalidate_relation(user.objid)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn stage_domain(
        &self,
        name: TableName<'_>,
        base: SqlType,
        default: Option<query::Expr>,
        checks: Vec<DomainCheck>,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let row = self.bound_type(base.oid())?;
        if !matches!(row.typtype.as_str(), "b" | "c" | "d" | "e" | "r" | "m") || row.typcollation != base.collation_oid() {
            return Err(Error::UnsupportedConstraint);
        }
        let mut domain = row.domain(w.oid()?, name.table, ns.oid, base.typmod().into());
        domain.typowner = self.actor;
        domain.typnotnull = checks.iter().any(|c| c.expression.is_none()).into();
        let default = match default {
            None if base.is_domain() => w.read.resolver().domain_default(base.oid())?,
            other => other,
        };
        let refs = self.bind_type_default(&mut domain, &base, default)?;
        w.insert_type_pair(domain.clone(), super::type_name::TypeOrigin::Declared)?;
        for check in checks {
            self.insert_domain_check(&domain, base.base_type(), check)?;
        }
        for dep in crate::DependencyEdge::references(ObjectAddress::row_type(domain.oid), &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        w.record_dependency(
            ObjectAddress::row_type(domain.oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )
    }

    fn bind_type_default(
        &self, domain: &mut TypeDefinition, base: &SqlType, default: Option<query::Expr>,
    ) -> Result<query::codec::References, Error> {
        let w = self.writer();
        let mut refs = query::codec::References::default();
        domain.typdefault = None;
        domain.typdefaultbin = None;
        if let Some(value) = default {
            if !value.sql_type().is_some_and(|ty| ty.oid() == base.base_type().oid()) {
                return Err(Error::UnsupportedConstraint);
            }
            let resolver = w.read.resolver().with_search_path(self.path);
            let (encoded, uses) = query::codec::encode_default_definition(value, &resolver)
                .map_err(|_| Error::UnsupportedConstraint)?;
            let node = String::from_utf8(encoded).map_err(|_| Error::InvalidCatalog)?;
            domain.typdefault = resolver.expression_definition(&node, Oid::INVALID, false)?;
            domain.typdefaultbin = Some(node);
            refs = uses;
        }
        if base.oid() >= Oid(FIRST) {
            refs.row_types.insert(base.oid());
        }
        self.lock_references(&refs)?;
        Ok(refs)
    }

    pub fn stage_domain_default(&self, oid: Oid, value: Option<query::Expr>) -> Result<(), Error> {
        let domain = self.owned_scalar_type(oid, true)?;
        let w = self.writer();
        let resolver = w.read.resolver().with_search_path(self.path);
        let base = resolver.resolve_type(domain.typbasetype, domain.typtypmod as i32, domain.typcollation)?;
        let mut next = domain.clone();
        let refs = self.bind_type_default(&mut next, &base, value)?;
        let object = ObjectAddress::row_type(oid);
        // A domain's normal dependencies are its namespace, declared base,
        // and expression references. Constraints have their own addresses.
        for old in w.read.outgoing(object)? {
            if old.deptype == "n" && old.refclassid != Namespace::DEF.oid {
                w.remove(&old)?;
            }
        }
        for dep in crate::DependencyEdge::references(object, &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        w.change(Some(&domain), Some(&next))?;
        w.invalidate_domain_users(oid)
    }

    pub fn stage_enum(&self, name: TableName<'_>, labels: &[&str]) -> Result<(), Error> {
        check_name(name.table)?;
        let mut members = Vec::with_capacity(labels.len());
        let mut seen = std::collections::BTreeSet::new();
        for (i, &label) in labels.iter().enumerate() {
            if label.len() > 63 || label.contains('\0') {
                return Err(Error::InvalidEnumLabel(label.into()));
            }
            if !seen.insert(label) {
                return Err(Error::DuplicateEnumLabel(label.into()));
            }
            members.push((label, (i + 1) as f32));
        }
        self.register_enum(name.schema, name.table, &members).map(|_| ())
    }

    pub(super) fn lock_scalar_type(&self, ty: &TypeDefinition, mode: ObjectLockMode) -> Result<(), Error> {
        self.lock_record(ty, catalog_storage::ObjectLockKind::Type, mode)
    }

    // Binding and DDL execution can observe different committed snapshots.
    // A just-removed referenced type requires rebinding the original command.
    pub(super) fn bound_type(&self, oid: Oid) -> Result<TypeDefinition, Error> {
        self.writer().read.get::<TypeDefinition>(oid)?.ok_or_else(|| {
            Error::Transaction(error::transaction::Failure::StaleSchema)
        })
    }

    pub fn lock_owned_type(&self, oid: Oid, domain: bool) -> Result<ObjectAddress, Error> {
        let ty = self.bound_type(oid)?;
        if ty.typtype == "c" && !domain {
            return Ok(self.lock_declared_composite(&ty)?.declared_address());
        }
        let row = self.owned_scalar_type(oid, domain)?;
        if row.typtype == "m" {
            return Err(Error::DependentObjects);
        }
        Ok(ObjectAddress::row_type(oid))
    }

    pub(super) fn owned_scalar_type(&self, oid: Oid, domain: bool) -> Result<TypeDefinition, Error> {
        let row = self.bound_type(oid)?;
        if !(row.is_declared_scalar() || row.typtype == "m") || (domain && row.typtype != "d") {
            return Err(Error::WrongObjectType);
        }
        if !self.writer().read.role_privilege(self.actor, row.typowner, "USAGE")? {
            return Err(Error::NotOwner(if domain { "domain" } else { "type" }, row.typname));
        }
        self.lock_scalar_type(&row, ObjectLockMode::AccessExclusive)?;
        Ok(row)
    }
}
