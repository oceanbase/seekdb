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

pub enum FunctionChange<'a> {
    RenameFunction(&'a str),
    RenameAggregate(&'a str),
    Cost(f32),
    Leakproof(bool),
    CommentFunction(Option<&'a str>),
    CommentAggregate(Option<&'a str>),
    Strict(bool),
    Volatility(Volatility),
    Owner(&'a str),
    Security(bool),
    Setting { name: &'a str, value: Option<String> },
    ResetSettings,
}

pub struct FunctionDefinition {
    pub security_definer: bool,
    pub config: Vec<String>,
    pub cost: f32,
    pub variadic: Oid,
    pub leakproof: bool,
    pub parallel: &'static str,
    pub kind: sql_types::postgres::routines::ProcedureKind,
    pub defaults: Vec<query::Expr>,
    pub replace: bool,
    pub standard: bool,
    pub atomic: bool,
    pub args: Vec<SqlType>,
    pub names: Vec<String>,
    pub outputs: Vec<(query::PlOutput, String, Oid)>,
    pub result: sql_types::SqlType,
    pub language: sql_types::postgres::routines::RoutineLanguage,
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

    pub fn stage_function(&self, name: TableName<'_>, def: FunctionDefinition, extension: Option<Oid>) -> Result<RecordIndexes, Error> {
        let (oid, indexes) = self.insert_function(name, def)?;
        if let Some(extension) = extension {
            self.writer().record_dependency(
                ObjectAddress::procedure(oid),
                ObjectAddress::whole(Extension::DEF.oid, extension),
                DependencyKind::Extension,
            )?;
        }
        Ok(indexes)
    }

    pub(super) fn insert_function(&self, name: TableName<'_>, def: FunctionDefinition) -> Result<(Oid, RecordIndexes), Error> {
        if def.leakproof && !self.superuser()? {
            return Err(Error::LeakproofRequiresSuperuser);
        }
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let language = if matches!(&def.body, query::FunctionBody::Wasm { .. }) {
            if !def.strict || !self.superuser()? { return Err(Error::UnsupportedConstraint); }
            Proc::WASM
        } else if def.internal { Oid(12) } else {
            match def.language {
                sql_types::postgres::routines::RoutineLanguage::Sql => Proc::SQL,
                sql_types::postgres::routines::RoutineLanguage::Procedural(oid) => {
                    w.read.check_procedural_language(oid)?;
                    oid
                }
            }
        };
        self.require_language(language)?;
        use sql_types::postgres::routines::ProcedureKind;
        let procedure = def.kind == ProcedureKind::Procedure;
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
            if old.prokind != def.kind { return Err(Error::WrongObjectType); }
            if old.prorettype != def.result.oid() || old.proretset != i64::from(def.returns_set) {
                return Err(Error::InvalidFunctionReplacement("return type"));
            }
            if def.language.is_procedural() && old.prorettype == Oid::RECORD {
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
                !def.language.is_procedural() || !def.body.valid_pl_outputs(&def.args, def.returns_set) || !def.notices.is_empty()))
            || matches!(&def.body, query::FunctionBody::SqlQuery { .. } if
                def.language.is_procedural() || !def.notices.is_empty())
            || def.args.len() != def.names.len()
            || !query::SqlFunction::valid_defaults(&def.args, &def.defaults)
            || (def.standard && def.language.is_procedural()) || (def.atomic && !def.standard)
            || if procedure {
                !matches!(def.result.oid(), Oid::VOID | Oid::RECORD)
                    || def.returns_set
                    || !Proc::valid_procedure_body(language, &def.body)
            } else {
                def.body.sql_type().is_none_or(|ty| ty.oid() != def.result.oid())
            }
        {
            return Err(Error::UnsupportedConstraint);
        }
        let needs_session = matches!(&def.body,
            query::FunctionBody::Block { .. } | query::FunctionBody::SqlQuery { .. });
        let probin = match &def.body {
            query::FunctionBody::Wasm { library, .. } => {
                if def.language.is_procedural() || def.internal || def.standard || def.returns_set
                    || !def.notices.is_empty() || library.is_empty() || def.source.is_empty() {
                    return Err(Error::UnsupportedConstraint);
                }
                Some(library.clone())
            }
            _ => None,
        };
        let mut names = def.names;
        let mut modes = vec!["i"; def.args.len()];
        let mut types = def.args.iter().map(SqlType::oid).collect::<Vec<_>>();
        if def.variadic != Oid::INVALID {
            *modes.last_mut().ok_or(Error::InvalidCatalog)? = "v";
        }
        let has_modes = def.variadic != Oid::INVALID || !def.outputs.is_empty();
        for (slot, output, ty) in def.outputs {
            let i = slot.position;
            if slot.inout {
                if types.get(i) != Some(&ty) {
                    return Err(Error::InvalidCatalog);
                }
                modes[i] = "b";
            } else if i <= types.len() {
                modes.insert(i, "o");
                names.insert(i, output);
                types.insert(i, ty);
            } else {
                return Err(Error::InvalidCatalog);
            }
        }
        let (body, mut refs) = query::codec::encode_body(
            query::codec::RoutineBody { assertions: def.assertions, cost: Some(def.cost), result: def.body, notices: def.notices, atomic: def.atomic },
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
            if let Some(old) = &previous {
                self.check_default_dependencies(old.oid, &dependencies)?;
            }
            refs.merge(dependencies);
            Some(String::from_utf8(encoded).map_err(|_| Error::InvalidCatalog)?)
        };
        // SQL-standard bodies are stored once as analyzed trees. Quoted
        // functions retain prosrc and the engine's compiled representation.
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
            proowner: self.actor, prosupport: Oid::INVALID, proparallel: def.parallel.into(), prosecdef: def.security_definer.into(), proleakproof: def.leakproof.into(), proacl: None,
            prolang: language,
            prorettype: def.result.oid(),
            pronargs: def.args.len().try_into()?,
            provariadic: def.variadic,
            proargtypes: signature,
            proallargtypes: has_modes.then(|| {
                sql_types::postgres::encode_text_array(types.iter().map(|ty| ty.0.to_string()))
            }),
            proargmodes: has_modes.then(|| {
                sql_types::postgres::encode_text_array(modes.into_iter().map(String::from))
            }),
            proargnames: names
                .iter()
                .any(|s| !s.is_empty())
                .then(|| sql_types::postgres::encode_text_array(names)),
            proisstrict: def.strict.into(),
            procost: (if language == Oid(12) { 1.0f32 } else { 100.0 }).into(),
            prorows: (if def.returns_set { 1000.0f32 } else { 0.0 }).into(),
            protrftypes: None,
            proretset: def.returns_set.into(),
            provolatile: def.volatility,
            prokind: def.kind,
            prosrc, probin, prosqlbody, pronargdefaults, proargdefaults,
            proconfig: (!def.config.is_empty()).then(|| sql_types::postgres::encode_text_array(def.config)),
            _body: body,
        };
        let mut indexes = RecordIndexes::default();
        if let Some(old) = previous {
            if old.proargnames.is_some() && old.proargnames != row.proargnames {
                let names = row.argument_names()?;
                for (index, name) in old.argument_names()?.into_iter().enumerate() {
                    if !name.is_empty() && names.get(index) != Some(&name) {
                        let signature = self.resolver().object_name(Oid::REGPROCEDURE, old.oid)?;
                        return Err(Error::ChangedInputName(name, signature));
                    }
                }
            }
            // A stored expression must still be evaluable without a session
            // after replacing its function under the same OID.
            if needs_session {
                self.check_session_dependencies(oid, row.prolang)?;
            } else if def.security_definer && self.needs_role_switch(&row)? {
                self.check_owner_dependencies(oid)?;
            }
            self.include_stale_indexes(&old, &row, &mut indexes)?;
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
                // Replacing a function body does not detach its extension membership.
                if dep.edge()?.kind != DependencyKind::Extension {
                    w.remove(&dep)?;
                }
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
        Ok((oid, indexes))
    }

    fn check_default_dependencies(
        &self,
        oid: Oid,
        dependencies: &query::codec::References,
    ) -> Result<(), Error> {
        let mut pending = dependencies.procedures.iter().copied().collect::<Vec<_>>();
        let mut visited = std::collections::BTreeSet::new();
        let reader = self.writer().read;
        while let Some(next) = pending.pop() {
            if next == oid {
                return Err(Error::InvalidFunctionReplacement(
                    "recursive parameter default",
                ));
            }
            if visited.insert(next) {
                pending.extend(
                    reader
                        .outgoing(ObjectAddress::procedure(next))?
                        .into_iter()
                        .filter(|d| d.refclassid == Proc::DEF.oid)
                        .map(|d| d.refobjid),
                );
            }
        }
        Ok(())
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

    pub(super) fn check_function_destination(&self, old: &Proc, name: &str, ns: Oid) -> Result<(), Error> {
        let read = self.writer().read;
        let key = procedure_key(name, &old.proargtypes, ns);
        if read.lookup::<Proc>(Oid(2691), &key)?.is_some() {
            let schema = read.require::<Namespace>(ns)?.nspname;
            let args = old.proargtypes.split_ascii_whitespace().map(|s| {
                let oid = Oid(s.parse().map_err(|_| Error::InvalidCatalog)?);
                read.resolver().format_type(oid, None)
            }).collect::<Result<Vec<_>, Error>>()?;
            return Err(Error::FunctionNameConflict(name.into(), args.join(", "), schema));
        }
        Ok(())
    }

    /// The standalone evaluator can neither open a session nor switch to
    /// the owner of a SECURITY DEFINER function.
    fn needs_role_switch(&self, row: &Proc) -> Result<bool, Error> {
        Ok(row.prokind == sql_types::postgres::routines::ProcedureKind::Function
            && row.prorettype != Oid::TRIGGER
            && self.resolver().load_function(row.clone())?.standalone_body().is_none())
    }

    /// While a function needs its owner's session, an index calling it takes
    /// no new keys and may retain those of deleted rows. Rebuild it before
    /// a change of the function makes it readable again.
    fn include_stale_indexes(&self, old: &Proc, new: &Proc, indexes: &mut RecordIndexes) -> Result<(), Error> {
        if old.prosecdef == 0 || !self.needs_role_switch(old)? || self.needs_role_switch(new)? {
            return Ok(());
        }
        for dep in self.function_users(old.oid)? {
            indexes.include_stale(self.writer().read, &dep)?;
        }
        indexes.lock_owners(self)
    }

    /// Stored objects that evaluate this function. An expression can reach
    /// it through the body of another function, an operator or a cast.
    fn function_users(&self, oid: Oid) -> Result<Vec<crate::records::Dependency>, Error> {
        let read = self.writer().read;
        let mut users = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut pending = vec![(Proc::DEF.oid, oid)];
        while let Some((class, id)) = pending.pop() {
            if !seen.insert((class, id)) { continue; }
            for dep in read.incoming(ObjectAddress::whole(class, id))? {
                if [Proc::DEF.oid, Operator::DEF.oid, Cast::DEF.oid].contains(&dep.classid) {
                    pending.push((dep.classid, dep.objid));
                } else {
                    users.push(dep);
                }
            }
        }
        Ok(users)
    }

    /// An INSERT or UPDATE evaluates a CHECK with its session's services, so
    /// the function can run as its owner. Other stored expressions cannot.
    fn check_owner_dependencies(&self, oid: Oid) -> Result<(), Error> {
        let mut users = Vec::new();
        for dep in self.function_users(oid)? {
            if dep.classid != Constraint::DEF.oid || self.writer().read.require::<Constraint>(dep.objid)?.contype != "c" {
                users.push(dep);
            }
        }
        self.check_dependencies(users, Proc::SQL).map_err(|error| match error {
            Error::UnsupportedConstraint => Error::UnsupportedRoutineSecurity,
            error => error,
        })
    }

    fn check_session_dependencies(&self, oid: Oid, language: Oid) -> Result<(), Error> {
        self.check_dependencies(self.function_users(oid)?, language)
    }

    fn check_dependencies(&self, users: Vec<crate::records::Dependency>, language: Oid) -> Result<(), Error> {
        let w = self.writer();
        for dep in users {
            // Domain CHECKs rebind SQL functions through the row-call
            // service. Other stored expressions can run without it.
            if dep.classid == Constraint::DEF.oid && language == Proc::SQL
                && w.read.require::<Constraint>(dep.objid)?.contypid != Oid::INVALID
            {
                continue;
            }
            // INSERT evaluates an ordinary column default in its session.
            if dep.classid == DefaultExpr::DEF.oid {
                let expr = w.read.require::<DefaultExpr>(dep.objid)?;
                let key = (i64::from(expr.adrelid) << 16) | expr.adnum;
                if w.read.require::<Attribute>(key)?.attgenerated.is_empty() { continue; }
            }
            // A policy can enter a procedural block, but not a SQL body.
            if dep.classid == Policy::DEF.oid && language == Proc::SQL {
                return Err(Error::UnsupportedConstraint);
            }
            if [Class::DEF.oid, Constraint::DEF.oid, DefaultExpr::DEF.oid, TypeDefinition::DEF.oid,
                OperatorClass::DEF.oid, AccessProcedure::DEF.oid]
                .contains(&dep.classid)
            {
                return Err(Error::UnsupportedConstraint);
            }
        }
        Ok(())
    }

    pub fn alter_function(&self, oid: Oid, change: FunctionChange<'_>) -> Result<RecordIndexes, Error> {
        let mut indexes = RecordIndexes::default();
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let old = w.read.require::<Proc>(oid)?;
        if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
            return Err(Error::NotOwner("function", old.proname));
        }
        let mut next = old.clone();
        match change {
            FunctionChange::CommentFunction(text) => {
                w.set_comment(ObjectAddress::procedure(oid), text)?;
                return Ok(indexes);
            }
            FunctionChange::CommentAggregate(text) => {
                if old.prokind != sql_types::postgres::routines::ProcedureKind::Aggregate {
                    return Err(Error::WrongObjectType);
                }
                w.set_comment(ObjectAddress::procedure(oid), text)?;
                return Ok(indexes);
            }
            FunctionChange::RenameFunction(name) => {
                check_name(name)?;
                if !self.superuser()? && !w.read.schema_access(
                    self.actor, old.pronamespace, sql_types::postgres::acl::Privileges::CREATE,
                )? {
                    let ns = w.read.require::<Namespace>(old.pronamespace)?;
                    return Err(Error::RelationPermission("schema", ns.nspname));
                }
                self.check_function_destination(&old, name, old.pronamespace)?;
                next.proname = name.into();
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::RenameAggregate(name) => {
                if old.prokind != sql_types::postgres::routines::ProcedureKind::Aggregate || !old.user_defined() {
                    return Err(Error::WrongObjectType);
                }
                check_name(name)?;
                let key = procedure_key(name, &old.proargtypes, old.pronamespace);
                if w.read.lookup::<Proc>(Oid(2691), &key)?.is_some() {
                    return Err(Error::FunctionExists(name.into()));
                }
                next.proname = name.into();
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Owner(name) => {
                let owner = w.read.role_id(name)?;
                if owner == old.proowner { return Ok(indexes); }
                if !w.read.role_privilege(self.actor, owner, "SET")? {
                    return Err(Error::CannotSetRole(name.into()));
                }
                if !self.superuser()? && !w.read.schema_access(
                    owner, old.pronamespace, sql_types::postgres::acl::Privileges::CREATE,
                )? {
                    let ns = w.read.require::<Namespace>(old.pronamespace)?;
                    return Err(Error::RelationPermission("schema", ns.nspname));
                }
                next.proowner = owner;
                w.transfer_acl(&old, &mut next)?;
                w.change_owned(Some(&old), Some(&next))?;
            }
            FunctionChange::Cost(cost) => {
                let resolver = self.resolver();
                let declaration = resolver.load_function(old.clone())?;
                let bytes = old
                    .prosqlbody
                    .as_deref()
                    .map(str::as_bytes)
                    .unwrap_or(&old._body);
                let (mut program, _) =
                    query::codec::decode_body(bytes, &declaration.args, &resolver)
                        .map_err(|_| Error::InvalidCatalog)?;
                program.cost = Some(cost);
                let (body, _) = query::codec::encode_body(program, &declaration.args, &resolver)
                    .map_err(|_| Error::InvalidCatalog)?;
                if old.prosqlbody.is_some() {
                    next.prosqlbody =
                        Some(String::from_utf8(body).map_err(|_| Error::InvalidCatalog)?);
                } else {
                    next._body = body;
                }
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Leakproof(leakproof) => {
                if leakproof && !self.superuser()? {
                    return Err(Error::LeakproofRequiresSuperuser);
                }
                next.proleakproof = leakproof.into();
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Volatility(volatility) => {
                if old.provolatile == volatility { return Ok(indexes); }
                next.provolatile = volatility;
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Strict(strict) => {
                if old.prolang == Proc::WASM && !strict { return Err(Error::UnsupportedConstraint); }
                if old.proisstrict == i64::from(strict) { return Ok(indexes); }
                next.proisstrict = strict.into();
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::ResetSettings => {
                next.proconfig = None;
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Setting { name, value } => {
                if value.is_some() {
                    if !old.user_defined() || old.prokind != sql_types::postgres::routines::ProcedureKind::Function
                        || old.prorettype == Oid::TRIGGER || old.prosqlbody.is_some()
                        || (old.prolang != Proc::PLPGSQL && (old.prolang != Proc::SQL
                            || old.proretset != 0 || old.provolatile != Volatility::Volatile))
                    {
                        return Err(Error::UnsupportedConstraint);
                    }
                    self.check_session_dependencies(oid, old.prolang)?;
                }
                let mut config = old.function_settings()?;
                config.retain(|item| !item.split_once('=').is_some_and(|(key, _)| key == name));
                if let Some(value) = value {
                    config.push(format!("{name}={value}"));
                }
                next.proconfig = (!config.is_empty()).then(|| sql_types::postgres::encode_text_array(config));
                w.change(Some(&old), Some(&next))?;
            }
            FunctionChange::Security(definer) => {
                if old.prorettype != Oid::TRIGGER
                    && old.prolang != Proc::SQL
                    && old.prolang != Proc::PLPGSQL
                {
                    return Err(Error::WrongObjectType);
                }
                if old.prosecdef == i64::from(definer) { return Ok(indexes); }
                next.prosecdef = definer.into();
                // An index key or policy accepted while the function ran as
                // its caller could no longer be evaluated.
                if definer && self.needs_role_switch(&next)? && !self.needs_role_switch(&old)? {
                    self.check_owner_dependencies(oid)?;
                }
                self.include_stale_indexes(&old, &next, &mut indexes)?;
                w.change(Some(&old), Some(&next))?;
            }
        }
        self.invalidate_function_users(oid)?;
        Ok(indexes)
    }

    fn invalidate_function_users(&self, oid: Oid) -> Result<(), Error> {
        let w = self.writer();
        // Stored expressions retain the function OID. Descriptors may also
        // hold a compiled program containing the previous invocation policy.
        for dep in self.function_users(oid)? {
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
                class if class == Policy::DEF.oid => w.read.require::<Policy>(id)?.polrelid,
                // The descriptor of a table contains the programs of its indexes.
                class if class == Class::DEF.oid => w.read.get::<IndexEntry>(id)?.map_or(id, |index| index.indrelid),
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
            return Err(Error::NotOwner(row.prokind.object_type(), row.proname));
        }
        Ok(ObjectAddress::procedure(oid))
    }
}
