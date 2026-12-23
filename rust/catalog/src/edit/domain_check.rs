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

//! Domain CHECK constraints are owned by pg_type. Validation visits each
//! physical table once even if several columns inherit the same check.
use super::*;
use catalog_storage::ObjectLockMode;
use std::collections::BTreeSet;

pub struct DomainCheck {
    pub name: Option<String>,
    /// None denotes a domain NOT NULL constraint, which has no conbin.
    pub expression: Option<query::Expr>,
    pub validated: bool,
}

pub struct DomainValidation {
    pub scans: Vec<(crate::Relation, Vec<usize>)>,
    /// As in DomainCheck, a NOT NULL validation has no expression.
    pub check: Option<crate::Check>,
}

impl CatalogEdit<'_> {
    /// Capture the predicate before the old attribute types disappear.
    pub fn domain_checks_for_fields(
        &self, relation: Oid, fields: impl Iterator<Item = i64>,
    ) -> Result<Vec<(StoredCheck, sql_types::SqlType)>, Error> {
        let read = self.writer().read;
        let mut checks = Vec::new();
        let mut seen = BTreeSet::new();
        for field in fields {
            for dep in read.incoming(ObjectAddress::column(relation, field)?)? {
                if dep.classid != Constraint::DEF.oid || !seen.insert(dep.objid) { continue; }
                let row = read.require::<Constraint>(dep.objid)?;
                if row.contypid == Oid::INVALID || row.contype != "c" { continue; }
                let (expr, refs) = read.domain_check_definition(&row)?;
                let resolver = read.resolver();
                let sql = resolver.render_domain_check(&expr, false)?;
                let ty = resolver.domain_type(row.contypid)?.ok_or(Error::InvalidCatalog)?;
                checks.push((StoredCheck { row, refs, sql }, ty));
            }
        }
        Ok(checks)
    }

    pub fn replace_domain_check(&self, stored: StoredCheck, expression: query::Expr) -> Result<(), Error> {
        let w = self.writer();
        let mut next = stored.row.clone();
        let resolver = w.read.resolver();
        let ty = resolver.domain_type(next.contypid)?.ok_or(Error::InvalidCatalog)?;
        let (bytes, refs) = query::codec::encode_domain_check(expression, ty.base_type().clone(), &resolver)
            .map_err(|_| Error::UnsupportedConstraint)?;
        if refs != stored.refs { return Err(Error::UnsupportedConstraint); }
        next.conbin = Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?);
        w.change(Some(&stored.row), Some(&next))?;
        w.invalidate_domain_users(next.contypid)
    }

    pub(super) fn insert_domain_check(
        &self,
        domain: &TypeDefinition,
        base: &sql_types::SqlType,
        check: DomainCheck,
    ) -> Result<Constraint, Error> {
        let w = self.writer();
        let suffix = if check.expression.is_some() { "check" } else { "not_null" };
        let generated = format!("{}_{suffix}", domain.typname);
        let conname = w.available_name(
            domain.typnamespace,
            domain.oid,
            check.name.as_deref().unwrap_or(&generated),
            check.name.is_none(),
            NameScope::Domain,
            None,
        )?;
        let oid = w.oid()?;
        let (conbin, refs) = if let Some(expr) = check.expression {
            let (bytes, refs) = query::codec::encode_domain_check(expr, base.clone(), &w.read.resolver())
                .map_err(|_| Error::UnsupportedConstraint)?;
            self.lock_references(&refs)?;
            (Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?), refs)
        } else {
            (None, query::codec::References::default())
        };
        check_name(&conname)?;
        let row = Constraint {
            oid,
            conname,
            connamespace: domain.typnamespace,
            contype: if conbin.is_some() { "c" } else { "n" }.into(),
            contypid: domain.oid,
            conrelid: Oid::INVALID,
            conindid: Oid::INVALID,
            condeferrable: 0,
            condeferred: 0,
            conperiod: 0,
            conparentid: Oid::INVALID,
            confrelid: Oid::INVALID,
            confkey: None,
            confupdtype: String::new(),
            confdeltype: String::new(), confdelsetcols: None,
            confmatchtype: String::new(),
            connoinherit: 0,
            conexclop: None,
            conkey: "{}".into(),
            conislocal: 1,
            coninhcount: 0,
            conenforced: 1,
            convalidated: check.validated.into(),
            conbin,
        };
        w.insert(&row)?;
        let owner = ObjectAddress::constraint(oid);
        w.record_dependency(
            owner,
            ObjectAddress::row_type(domain.oid),
            DependencyKind::Auto,
        )?;
        for dep in crate::DependencyEdge::references(owner, &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }

        Ok(row)
    }

    pub(super) fn domain_constraint(&self, domain: &TypeDefinition, name: &str) -> Result<Constraint, Error> {
        self.writer()
            .read
            .children::<Constraint>(Oid(2666), domain.oid)?
            .into_iter()
            .find(|c| c.conname == name)
            .ok_or_else(|| Error::DomainConstraintNotFound(name.into(), domain.typname.clone()))
    }

    pub fn domain_check_for_drop(
        &self,
        oid: Oid,
        name: &str,
        if_exists: bool,
    ) -> Result<Option<ObjectAddress>, Error> {
        let domain = self.owned_scalar_type(oid, true)?;
        match self.domain_constraint(&domain, name) {
            Ok(row) => {
                let w = self.writer();
                if row.contype == "n" {
                    let mut next = domain.clone();
                    next.typnotnull = 0;
                    w.change(Some(&domain), Some(&next))?;
                }
                w.invalidate_domain_users(oid)?;
                Ok(Some(ObjectAddress::constraint(row.oid)))
            }
            Err(Error::DomainConstraintNotFound(..)) if if_exists => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn domain_not_null_for_drop(&self, oid: Oid) -> Result<Option<ObjectAddress>, Error> {
        let domain = self.owned_scalar_type(oid, true)?;
        if domain.typnotnull == 0 {
            return Ok(None);
        }
        let row = self.writer().read.children::<Constraint>(Oid(2666), oid)?
            .into_iter().find(|c| c.contype == "n").ok_or(Error::InvalidCatalog)?;
        self.domain_check_for_drop(oid, &row.conname, false)
    }

    pub fn stage_domain_check(
        &self,
        oid: Oid,
        check: DomainCheck,
    ) -> Result<Option<DomainValidation>, Error> {
        let domain = self.owned_scalar_type(oid, true)?;
        let w = self.writer();
        let ty = w
            .read
            .resolver()
            .domain_type(oid)?
            .ok_or(Error::InvalidCatalog)?;
        if check.expression.is_none() {
            if domain.typnotnull != 0 {
                return Ok(None);
            }
            let mut next = domain.clone();
            next.typnotnull = 1;
            w.change(Some(&domain), Some(&next))?;
        }
        let row = self.insert_domain_check(&domain, ty.base_type(), check)?;
        let validation = self.domain_validation(&domain, &row, true)?;
        w.invalidate_domain_users(oid)?;
        Ok(validation)
    }

    pub fn stage_domain_validation(
        &self,
        oid: Oid,
        name: &str,
    ) -> Result<Option<DomainValidation>, Error> {
        let domain = self.owned_scalar_type(oid, true)?;
        let before = self.domain_constraint(&domain, name)?;
        if before.convalidated != 0 {
            return Ok(None);
        }
        let mut row = before.clone();
        row.convalidated = 1;
        self.writer().change(Some(&before), Some(&row))?;
        self.domain_validation(&domain, &row, false)
    }

    fn domain_validation(
        &self,
        domain: &TypeDefinition,
        row: &Constraint,
        adding: bool,
    ) -> Result<Option<DomainValidation>, Error> {
        let read = self.writer().read;
        let users = read.domain_users(domain.oid)?;
        // The domain lock protects new columns, including ones declared
        // through descendants. Rebind if a lock wait changed that set.
        let latest = self.tx.view()?;
        if latest.version() != self.snapshot.version()
            && self
                .catalog
                .local(latest.as_ref())
                .domain_users(domain.oid)?
                != users
        {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        let mut tables = std::collections::BTreeMap::<Oid, BTreeSet<Oid>>::new();
        for dep in users {
            if row.convalidated != 0 && dep.classid == TypeDefinition::DEF.oid {
                let ty = read.require::<TypeDefinition>(dep.objid)?;
                if ty.typelem == dep.refobjid
                    || (ty.typtype == "r" && read.require::<RangeDefinition>(ty.oid)?.rngsubtype == dep.refobjid)
                {
                    // An enclosing array or range does not expose the domain
                    // as a column slot for heap validation.
                    let subtype = read.require::<TypeDefinition>(dep.refobjid)?;
                    for user in read.type_references(ty.oid)? {
                        if user.classid == Class::DEF.oid && user.objsubid > 0 {
                            read.reject_stored_domain_field(&subtype, &user)?;
                        }
                    }
                }
            }
            if dep.classid == Class::DEF.oid && dep.objsubid > 0 {
                tables.entry(dep.objid).or_default().insert(dep.refobjid);
            }
        }
        if row.convalidated != 0 {
            read.check_enclosing_types(domain, tables.keys().copied())?;
        }
        let mut scans = Vec::new();
        for (id, types) in tables {
            let table = read.require::<Class>(id)?;
            if !matches!(table.relkind.as_str(), "r" | "p") {
                continue;
            }
            // NOT VALID also changes the checks enforced by new writers.
            let mode = if adding {
                ObjectLockMode::AccessExclusive
            } else {
                ObjectLockMode::ShareUpdateExclusive
            };
            let table = self.lock_relation_path(table, mode)?;
            if row.convalidated == 0 || table.relkind == "p" {
                continue;
            }
            let relation = read.cached_relation(&table, || read.open(&table))?;
            let slots = relation
                .codec()
                .columns()
                .iter()
                .enumerate()
                .filter_map(|(slot, col)| {
                    types
                        .contains(&col.column_type.sql_type.oid())
                        .then_some(slot)
                })
                .collect::<Vec<_>>();
            if !slots.is_empty() {
                scans.push((relation, slots));
            }
        }
        if scans.is_empty() {
            return Ok(None);
        }
        let check = (row.contype != "n")
            .then(|| read.compile_domain_check(row, 0, &domain.typname, domain.typnamespace)).transpose()?;
        Ok(Some(DomainValidation { scans, check }))
    }
}

impl Reader<'_> {
    fn reject_stored_domain_field(self, domain: &TypeDefinition, dep: &Dependency) -> Result<Class, Error> {
        let outer = self.require::<Class>(dep.objid)?;
        if outer.relkind == "r" {
            let attr = self.require::<Attribute>(
                (i64::from(outer.oid) << 16) | i64::from(dep.objsubid),
            )?;
            return Err(Error::CompositeTypeInUse(
                domain.typname.clone(),
                format!(r#"column "{}.{}""#, outer.relname, attr.attname),
            ));
        }
        Ok(outer)
    }

    // A field embedded in a stored record has no independent column slot.
    // An unused descriptor or a view alone does not require a heap scan.
    fn check_enclosing_types(
        self,
        domain: &TypeDefinition,
        owners: impl Iterator<Item = Oid>,
    ) -> Result<(), Error> {
        let mut pending = owners.collect::<Vec<_>>();
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let owner = self.require::<Class>(id)?;
            if owner.reltype == Oid::INVALID {
                continue;
            }
            for dep in self.record_dependents(owner.reltype)? {
                if dep.classid != Class::DEF.oid || dep.objsubid == 0 {
                    continue;
                }
                let outer = self.reject_stored_domain_field(domain, &dep)?;
                pending.push(outer.oid);
            }
        }
        Ok(())
    }
}
