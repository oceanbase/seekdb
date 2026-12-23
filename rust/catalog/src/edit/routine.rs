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
use sql_types::{postgres::routines::Volatility, SqlType};

pub struct FunctionDefinition {
    pub extension: Option<Oid>,
    pub module: Option<String>,
    pub procedure: bool,
    pub security_definer: bool,
    pub errors_only: bool,
    pub parallel: &'static str,
    pub leakproof: bool,
    pub replace: bool,
    pub defaults: Vec<query::Expr>,
    pub standard: bool,
    pub atomic: bool,
    pub args: Vec<SqlType>,
    pub variadic: Oid,
    pub names: Vec<String>,
    pub result: sql_types::SqlType,
    pub plpgsql: bool,
    pub internal: bool,
    pub strict: bool,
    pub assertions: Vec<query::FunctionAssertion>,
    pub notices: Vec<query::FunctionNotice>,
    pub returns_set: bool,
    pub volatility: Volatility,
    pub source: String,
    pub body: query::FunctionBody,
}

impl CatalogEdit<'_> {
    pub(super) fn require_language(&self, oid: Oid) -> Result<(), Error> {
        use sql_types::postgres::acl::Privileges;
        let read = self.writer().read;
        let row = read.require::<Language>(oid)?;
        if !self.superuser()? && (row.lanpltrusted == 0
            || !read.has_acl(&row, self.actor, Privileges::USAGE, Privileges::default())?)
        {
            return Err(Error::RelationPermission("language", row.lanname));
        }
        Ok(())
    }

    pub fn stage_aggregate(&self, name: TableName<'_>, input: Oid, state: Oid, transition: Oid) -> Result<(), Error> {
        use sql_types::postgres::{builtins::procedure, routines::ProcedureKind};
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let base = if input >= Oid(FIRST) {
            let ty = self.bound_type(input)?;
            self.require_type_usage(&ty)?;
            if ty.typtype != "d" { return Err(Error::UnsupportedConstraint); }
            ty.typbasetype
        } else { input };
        if !matches!(transition, procedure::INT4PL | procedure::INT4_SUM)
            || procedure::signature(transition).is_none_or(|s| s.args != [state, base] || s.result != state)
        {
            return Err(Error::UnsupportedConstraint);
        }
        w.read.resolver().with_search_path(self.path).require_execute(transition)?;
        let signature = argument_vector(&[input]);
        let key = procedure_key(name.table, &signature, ns.oid);
        if w.read.lookup::<Proc>(Oid(2691), &key)?.is_some() {
            return Err(Error::FunctionExists(name.table.into()));
        }
        let oid = w.oid()?;
        let mut refs = query::codec::References::default();
        if input >= Oid(FIRST) { refs.row_types.insert(input); }
        self.lock_references(&refs)?;
        w.insert_with_defaults(&Proc {
            oid, proname: name.table.into(), pronamespace: ns.oid, proowner: self.actor,
            proparallel: "u".into(), prosecdef: 0, proleakproof: 0, proacl: None, prolang: INTERNAL_LANGUAGE,
            prorettype: state, pronargs: 1, provariadic: Oid::INVALID, proargtypes: signature,
            proargnames: None, proisstrict: 0, proretset: 0, provolatile: Volatility::Immutable,
            prokind: ProcedureKind::Aggregate, prosrc: "aggregate_dummy".into(), probin: None, prosqlbody: None, proconfig: None,
            pronargdefaults: 0, proargdefaults: None, _body: Vec::new(),
        }, ns.oid)?;
        w.change(None, Some(&crate::bootstrap::aggregate::ordinary(oid, transition, Oid::INVALID, state)))?;
        let address = ObjectAddress::procedure(oid);
        w.record_dependency(address, ObjectAddress::namespace(ns.oid), DependencyKind::Normal)?;
        if input >= Oid(FIRST) {
            w.record_dependency(address, ObjectAddress::row_type(input), DependencyKind::Normal)?;
        }
        Ok(())
    }

    pub fn stage_function(&self, name: TableName<'_>, def: FunctionDefinition) -> Result<RecordIndexes, Error> {
        if def.leakproof && !self.superuser()? {
            return Err(Error::LeakproofRequiresSuperuser);
        }
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let wasm = matches!(def.body, query::FunctionBody::Wasm { .. });
        let language = if wasm {
            WASM_LANGUAGE
        } else if def.internal {
            INTERNAL_LANGUAGE
        } else if def.plpgsql {
            PLPGSQL_LANGUAGE
        } else {
            SQL_LANGUAGE
        };
        self.require_language(language)?;
        use sql_types::postgres::routines::ProcedureKind;
        let kind = if def.procedure { ProcedureKind::Procedure } else { ProcedureKind::Function };
        let signature = signature_vector(&def.args);
        let key = procedure_key(name.table, &signature, ns.oid);
        let previous = w.read.lookup::<Proc>(Oid(2691), &key)?;
        if let Some(old) = &previous {
            if !def.replace {
                return Err(Error::FunctionExists(name.table.into()));
            }
            self.lock_procedure(old.oid, ObjectLockMode::AccessExclusive)?;
            if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
                return Err(Error::NotOwner("function", old.proname.clone()));
            }
            if w.read.outgoing(ObjectAddress::procedure(old.oid))?.iter().any(|dep| dep.deptype == "e") {
                return Err(Error::DependentObjects);
            }
            if old.pronargdefaults > def.defaults.len() as i64 {
                return Err(Error::RemoveFunctionDefaults);
            }
            if old.prokind != kind || old.prorettype != def.result.oid() || old.proretset != i64::from(def.returns_set) {
                return Err(Error::InvalidFunctionReplacement("return type"));
            }
            if def.plpgsql && old.prorettype == Oid::RECORD {
                let resolver = self.resolver();
                let previous = resolver.function_definition(old.clone())?.0;
                if let (query::FunctionBody::Block { outputs: before, .. },
                        query::FunctionBody::Block { outputs: after, .. }) = (&previous.body, &def.body) {
                    if before != after {
                        return Err(Error::ChangedOutputColumns(resolver.object_name(Oid::REGPROCEDURE, old.oid)?));
                    }
                }
            }
        }
        if (matches!(&def.body, query::FunctionBody::Block { .. } if
                !def.plpgsql || !def.body.valid_pl_outputs(&def.args, def.returns_set) || !def.notices.is_empty()))
            || def.args.len() != def.names.len()
            || !query::SqlFunction::valid_defaults(&def.args, &def.defaults)
            || (def.standard && def.plpgsql) || (def.atomic && !def.standard)
            || def
                .body
                .sql_type()
                .is_none_or(|ty| if def.procedure { def.result.oid() != Oid::VOID || language != SQL_LANGUAGE || def.returns_set } else { ty.oid() != def.result.oid() })
        {
            return Err(Error::UnsupportedConstraint);
        }
        if wasm != def.module.is_some() || (wasm && (!def.strict || def.returns_set || !self.superuser()?)) {
            return Err(Error::UnsupportedConstraint);
        }
        let needs_session = !matches!(&def.body, query::FunctionBody::Expression(_));
        let (body, mut refs) = if matches!(def.body, query::FunctionBody::SqlSource(_)) {
            if def.standard || def.plpgsql || def.returns_set || def.source.is_empty() || !def.notices.is_empty() {
                return Err(Error::UnsupportedConstraint);
            }
            (Vec::new(), query::codec::References::default())
        } else {
            query::codec::encode_body(
                query::codec::RoutineBody { result: def.body, assertions: def.assertions, notices: def.notices, atomic: def.atomic },
                &def.args, &w.read.resolver(),
            ).map_err(|_| Error::UnsupportedConstraint)?
        };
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
        let (prosrc, prosqlbody, body) = if def.standard {
            (String::new(), Some(String::from_utf8(body).map_err(|_| Error::InvalidCatalog)?), Vec::new())
        } else {
            (def.source, None, body)
        };
        refs.row_types.extend(def.args.iter().chain([&def.result])
            .filter(|ty| ty.oid() >= Oid(FIRST)).map(|ty| ty.oid()));
        self.lock_references(&refs)?;
        let oid = match &previous {
            Some(old) => old.oid,
            None => w.oid()?,
        };
        let mut row = Proc {
            oid,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: self.actor, proparallel: def.parallel.into(), prosecdef: def.security_definer.into(), proleakproof: def.leakproof.into(), proacl: None,
            prolang: language,
            prorettype: def.result.oid(),
            pronargs: def.args.len().try_into()?,
            provariadic: def.variadic,
            proargtypes: signature,
            proargnames: def
                .names
                .iter()
                .any(|s| !s.is_empty())
                .then(|| sql_types::postgres::encode_text_array(def.names)),
            proisstrict: def.strict.into(),
            proretset: def.returns_set.into(),
            provolatile: def.volatility,
            prokind: kind,
            prosrc, probin: def.module, prosqlbody, pronargdefaults, proargdefaults,
            proconfig: def.errors_only.then(|| "{client_min_messages=error}".into()),
            _body: body,
        };
        let mut indexes = RecordIndexes::default();
        if let Some(old) = previous {
            if old.proargnames.is_some() && old.proargnames != row.proargnames {
                return Err(Error::InvalidFunctionReplacement("name of input parameter"));
            }
            if needs_session && w.read.incoming(ObjectAddress::procedure(oid))?.iter().any(|dep| {
                [Class::DEF.oid, Constraint::DEF.oid, DefaultExpr::DEF.oid, TypeDefinition::DEF.oid]
                    .contains(&dep.classid)
            }) {
                return Err(Error::UnsupportedConstraint);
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
        if let Some(extension) = def.extension {
            w.record_dependency(ObjectAddress::procedure(oid),
                ObjectAddress::whole(Extension::DEF.oid, extension), DependencyKind::Extension)?;
        }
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

    pub fn change_function_owner(&self, oid: Oid, to: &str) -> Result<(), Error> {
        let read = self.writer().read;
        let row = read.require::<Proc>(oid)?;
        if !row.user_defined() {
            return Err(Error::WrongObjectType);
        }
        let owner = read.role_id(to)?;
        if owner == row.proowner {
            return Ok(());
        }
        if !self.superuser()? {
            if !read.role_privilege(self.actor, row.proowner, "USAGE")? {
                return Err(Error::NotOwner(row.prokind.object_type(), row.proname));
            }
            if !read.role_privilege(self.actor, owner, "SET")? {
                return Err(Error::CannotSetRole(to.into()));
            }
            if !read.schema_access(owner, row.pronamespace, sql_types::postgres::acl::Privileges::CREATE)? {
                let schema = read.require::<Namespace>(row.pronamespace)?;
                return Err(Error::RelationPermission("schema", schema.nspname));
            }
        }
        self.reassign_object(ObjectAddress::procedure(oid), owner)
    }

    pub fn set_function_strict(&self, oid: Oid, strict: bool) -> Result<(), Error> {
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let old = w.read.require::<Proc>(oid)?;
        if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
            return Err(Error::NotOwner("function", old.proname));
        }
        if old.prolang == WASM_LANGUAGE && !strict {
            return Err(Error::UnsupportedConstraint);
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
                class if class == Constraint::DEF.oid => {
                    let check = w.read.require::<Constraint>(id)?;
                    if check.contypid != Oid::INVALID {
                        w.invalidate_domain_users(check.contypid)?;
                        continue;
                    }
                    check.conrelid
                }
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

    pub fn stage_function_comment(&self, oid: Oid, text: Option<&str>) -> Result<(), Error> {
        let address = self.owned_function(oid, ObjectLockMode::ShareUpdateExclusive)?;
        self.writer().set_comment(address, text)
    }

    pub fn function_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        self.owned_function(oid, ObjectLockMode::AccessExclusive)
    }

    fn owned_function(&self, oid: Oid, mode: ObjectLockMode) -> Result<ObjectAddress, Error> {
        self.lock_procedure(oid, mode)?;
        let read = self.writer().read;
        let row = read.require::<Proc>(oid)?;
        if !read.role_privilege(self.actor, row.proowner, "USAGE")? {
            return Err(Error::NotOwner(row.prokind.object_type(), row.proname));
        }
        Ok(ObjectAddress::procedure(oid))
    }
}
