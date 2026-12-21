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
use crate::DependencyEdge;
use catalog_storage::ObjectLockMode;
use sql_types::{postgres::routines::{ProcedureKind, Volatility}, SqlType};

pub struct FunctionDefinition {
    pub replace: bool,
    pub defaults: Vec<query::Expr>,
    pub standard: bool,
    pub atomic: bool,
    pub args: Vec<SqlType>,
    pub parameters: Vec<(char, String, Oid)>,
    pub result: sql_types::SqlType,
    pub plpgsql: bool,
    pub strict: bool,
    pub notices: Vec<query::FunctionNotice>,
    pub returns_set: bool,
    pub volatility: Volatility,
    pub source: String,
    pub body: query::FunctionBody,
}

fn recursive_default(expr: &query::Expr, replacing: Option<Oid>, depth: u8) -> bool {
    if let query::Expr::Call {
        function: query::Function::Sql { supplied, skipped, .. }, sql: Some(callee), ..
    } = expr {
        if (*skipped != 0 || *supplied != callee.args.len()) &&
            (Some(callee.oid) == replacing || depth >= crate::MAX_DEFAULT_DEPTH
                || callee.defaults.iter().any(|d| recursive_default(d, replacing, depth + 1)))
        {
            return true;
        }
    }
    expr.any_child(|e| recursive_default(e, replacing, depth))
}

impl CatalogEdit<'_> {
    pub fn stage_function(&self, name: TableName<'_>, def: FunctionDefinition) -> Result<RecordIndexes, Error> {
        check_name(name.table)?;
        let w = self.writer();
        let signature = signature_vector(&def.args);
        let namespace = w.read.namespace(name.schema)?.ok_or(Error::SchemaNotFound)?;
        let key = procedure_key(name.table, &signature, namespace);
        let previous = w.read.lookup::<Proc>(Proc::SIGNATURE_INDEX, &key)?;
        // Seeded aggregates and window functions live in a protected schema.
        // Diagnose a kind conflict for the owner before rejecting any edit.
        if let Some(old) = &previous {
            if def.replace && old.prokind != ProcedureKind::Function {
                if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
                    return Err(Error::NotOwner("function", old.proname.clone()));
                }
                return Err(Error::RoutineKindChange);
            }
        }
        let ns = self.creation_namespace(w.read, name.schema)?;
        if let Some(old) = &previous {
            if !def.replace {
                return Err(Error::FunctionExists(name.table.into()));
            }
            self.lock_procedure(old.oid, ObjectLockMode::AccessExclusive)?;
            if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
                return Err(Error::NotOwner("function", old.proname.clone()));
            }
            if old.pronargdefaults > def.defaults.len() as i64 {
                return Err(Error::RemoveFunctionDefaults);
            }
            if old.prorettype != def.result.oid() || old.proretset != i64::from(def.returns_set) {
                return Err(Error::InvalidFunctionReplacement("return type"));
            }
        }
        if (matches!(&def.body, query::FunctionBody::Block { outputs, .. } if
                !def.plpgsql || def.returns_set == outputs.is_empty() || def.volatility != Volatility::Volatile || !def.notices.is_empty()))
            || def.parameters.iter().filter(|(mode, ..)| !matches!(mode, 'o' | 't'))
                .map(|(_, _, ty)| *ty).ne(def.args.iter().map(SqlType::oid))
            || !query::SqlFunction::valid_defaults(&def.args, &def.defaults)
            || def.defaults.iter().any(|value| recursive_default(value, previous.as_ref().map(|p| p.oid), 1))
            || matches!(&def.body, query::FunctionBody::Query { stored, .. }
                if def.plpgsql || stored.is_some() != def.standard)
            || (def.standard && def.plpgsql) || (def.atomic && !def.standard)
            || def.body.result_oid() != Some(def.result.oid())
        {
            return Err(Error::UnsupportedConstraint);
        }
        // The validator may produce a scalar expression, but only standard
        // SQL bodies and PL programs retain analyzed trees.
        let result = match def.body {
            query::FunctionBody::Expression(_) if !def.plpgsql && !def.standard =>
                query::FunctionBody::Query { result: def.result.oid(), stored: None, scalar: true },
            body => body,
        };
        let (body, mut refs) = query::codec::encode_body(
            query::codec::RoutineBody { result, notices: def.notices, atomic: def.atomic },
            &def.args, &w.read.resolver(),
        ).map_err(|_| Error::UnsupportedConstraint)?;
        let immutable_defaults = def.defaults.iter()
            .all(|value| !value.exceeds_volatility(Volatility::Immutable));
        let pronargdefaults = def.defaults.len().try_into()?;
        let proargdefaults = if def.defaults.is_empty() {
            None
        } else {
            let (encoded, dependencies) = query::codec::encode_argument_defaults(
                def.defaults, &w.read.resolver(),
            ).map_err(|_| Error::UnsupportedConstraint)?;
            refs.merge(dependencies);
            Some(String::from_utf8(encoded).map_err(|_| Error::InvalidCatalog)?)
        };
        // SQL-standard bodies are stored once as analyzed trees. Quoted
        // functions retain prosrc and an execution-mode header.
        let (prosrc, prosqlbody, body) = if def.standard {
            (String::new(), Some(String::from_utf8(body).map_err(|_| Error::InvalidCatalog)?), Vec::new())
        } else {
            (def.source, None, body)
        };
        refs.row_types.extend(def.parameters.iter().map(|(_, _, oid)| *oid)
            .chain([def.result.oid()]).filter(|oid| *oid >= Oid(FIRST)));
        self.lock_references(&refs)?;
        let oid = match &previous {
            Some(old) => old.oid,
            None => w.oid()?,
        };
        let detailed = def.parameters.iter().any(|(mode, ..)| *mode != 'i');
        let variadic = def.parameters.iter().find(|(mode, ..)| *mode == 'v')
            .and_then(|(_, _, ty)| ty.array_element()).unwrap_or(Oid::INVALID);
        let mut row = Proc {
            oid,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: self.actor, proparallel: "u".into(), prosecdef: 0, proleakproof: 0, proacl: None,
            prolang: if def.plpgsql { Proc::PLPGSQL } else { Proc::SQL },
            prorettype: def.result.oid(),
            pronargs: def.args.len().try_into()?,
            provariadic: variadic,
            proargtypes: signature,
            proallargtypes: detailed.then(|| sql_types::postgres::encode_text_array(
                def.parameters.iter().map(|(_, _, ty)| ty.0.to_string()))),
            proargmodes: detailed.then(|| sql_types::postgres::encode_text_array(
                def.parameters.iter().map(|(mode, ..)| mode.to_string()))),
            proargnames: def.parameters.iter().any(|(_, name, _)| !name.is_empty())
                .then(|| sql_types::postgres::encode_text_array(
                    def.parameters.iter().map(|(_, name, _)| name.clone()))),
            proisstrict: def.strict.into(),
            proretset: def.returns_set.into(),
            provolatile: def.volatility,
            prokind: ProcedureKind::Function,
            prosrc, prosqlbody, pronargdefaults, proargdefaults,
            _body: body,
        };
        let mut indexes = RecordIndexes::default();
        if let Some(old) = previous {
            let prior = old.call_signature()?;
            let replacement = row.call_signature()?;
            if old.prorettype == Oid::RECORD && prior.outputs != replacement.outputs {
                return Err(Error::InvalidFunctionReplacement("return type"));
            }
            if prior.names.iter().zip(&replacement.names)
                .any(|(old, new)| !old.is_empty() && old != new) {
                return Err(Error::InvalidFunctionReplacement("name of input parameter"));
            }
            // Calls stored with omitted arguments load the new defaults.
            // Refresh physical keys before publishing that change. Views
            // and ordinary column defaults are evaluated on demand.
            if old.proargdefaults != row.proargdefaults {
                for dep in w.read.incoming(ObjectAddress::procedure(oid))? {
                    if indexes.include_index(w.read, &dep, None)? {
                        continue;
                    }
                    if dep.classid == DefaultExpr::DEF.oid {
                        let expr = w.read.require::<DefaultExpr>(dep.objid)?;
                        let key = (i64::from(expr.adrelid) << 16) | expr.adnum;
                        if w.read.require::<Attribute>(key)?.attgenerated.is_empty() {
                            continue;
                        }
                    }
                    if [Class::DEF.oid, Constraint::DEF.oid, DefaultExpr::DEF.oid].contains(&dep.classid) {
                        return Err(Error::DependentObjects);
                    }
                }
                if !indexes.is_empty() && (!immutable_defaults || def.volatility != Volatility::Immutable) {
                    return Err(Error::DependentObjects);
                }
                indexes.lock_owners(self)?;
            }
            row.proowner = old.proowner;
            row.proacl.clone_from(&old.proacl);
            w.change(Some(&old), Some(&row))?;
            // Keep callers bound to the same OID. Only the new body and
            // signature determine which objects the function depends on.
            for dep in w.read.outgoing(ObjectAddress::procedure(oid))? {
                w.remove(&dep)?;
            }
            self.invalidate_function_users(oid)?;
        } else {
            w.insert_with_defaults(&row, ns.oid)?;
        }
        for dep in DependencyEdge::references(ObjectAddress::procedure(oid), &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        w.record_dependency(
            ObjectAddress::procedure(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        Ok(indexes)
    }

    pub(super) fn lock_procedure(&self, oid: Oid, mode: ObjectLockMode) -> Result<(), Error> {
        let row = self.writer().read.get::<Proc>(oid)?.ok_or_else(|| {
            Error::Transaction(error::transaction::Failure::StaleSchema)
        })?;
        if !row.user_defined() {
            return Err(Error::WrongObjectType);
        }
        self.lock_record(&row, catalog_storage::ObjectLockKind::Procedure, mode)
    }

    pub fn set_function_strict(&self, oid: Oid, strict: bool) -> Result<(), Error> {
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let old = w.read.require::<Proc>(oid)?;
        if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
            return Err(Error::NotOwner("function", old.proname));
        }
        if old.proisstrict == i64::from(strict) {
            return Ok(());
        }
        let mut next = old.clone();
        next.proisstrict = strict.into();
        w.change(Some(&old), Some(&next))?;
        self.invalidate_function_users(oid)
    }

    fn invalidate_function_users(&self, oid: Oid) -> Result<(), Error> {
        let w = self.writer();
        // Stored expressions retain the function OID. Descriptors may also
        // hold a compiled program containing the previous invocation policy.
        for dep in w.read.incoming(ObjectAddress::procedure(oid))? {
            let object = dep.edge()?.dependent;
            let id = object.object_id;
            let relation = match object.class_id {
                class if class == Constraint::DEF.oid => w.read.require::<Constraint>(id)?.conrelid,
                class if class == DefaultExpr::DEF.oid => w.read.require::<DefaultExpr>(id)?.adrelid,
                class if class == Rewrite::DEF.oid => w.read.require::<Rewrite>(id)?.ev_class,
                class if class == TypeDefinition::DEF.oid => {
                    w.invalidate_domain_users(id)?;
                    continue;
                }
                class if class == Class::DEF.oid => id,
                _ => continue,
            };
            w.invalidate_relation(relation)?;
        }
        Ok(())
    }

    pub fn function_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        let read = self.writer().read;
        let row = read.require::<Proc>(oid)?;
        if !read.role_privilege(self.actor, row.proowner, "USAGE")? {
            return Err(Error::NotOwner("function", row.proname));
        }
        Ok(ObjectAddress::procedure(oid))
    }
}
