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
use query::{Candidate, SqlFunction};
use sql_types::{postgres::routines::RoutineLanguage, SqlType};
use std::sync::Arc;

impl Reader<'_> {
    pub(crate) fn check_procedural_language(self, oid: Oid) -> Result<()> {
        if self.require::<Language>(oid)?.lanispl == 0 {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

impl Proc {
    pub(crate) fn function_settings(&self) -> Result<Vec<String>> {
        self.proconfig.as_deref().map(|raw| {
            sql_types::postgres::decode_text_array(raw).ok_or(Error::InvalidCatalog)
        }).transpose().map(Option::unwrap_or_default)
    }

    pub(super) fn unqualified_label(&self) -> String {
        // Additional overloads may exist outside the local seed. Apply that
        // information only to a builtin still bearing its original name.
        if self.pronamespace == PG_CATALOG
            && sql_types::postgres::builtins::procedure::signature(self.oid)
                .is_some_and(|entry| entry.name() == self.proname)
        {
            return sql_types::postgres::routines::procedure_label(self.oid).into_owned();
        }
        identifier::quote(self.proname.clone())
    }

    pub(crate) const WASM: Oid = Oid(15991);
    pub(crate) const C: Oid = Oid(13);
    pub(crate) const SQL: Oid = Oid(14);
    pub(crate) const PLPGSQL: Oid = sql_types::postgres::routines::PLPGSQL_LANGUAGE;
    pub(crate) const PLPGSQL_HANDLER: Oid = Oid(13808);

    /// SQL procedures can discard a SELECT result. A PL/pgSQL procedure
    /// stores its complete block without an output signature.
    pub(crate) fn valid_procedure_body(language: Oid, body: &query::FunctionBody) -> bool {
        match language {
            Self::SQL => body.sql_type().is_some(),
            Self::PLPGSQL => matches!(body,
                query::FunctionBody::Block { result: Oid::VOID, outputs, bindings }
                    if outputs.is_empty() && bindings.is_empty()),
            _ => false,
        }
    }

    pub(crate) fn user_defined(&self) -> bool {
        matches!(self.prolang, Self::SQL | Self::PLPGSQL)
            || (matches!(self.prolang, Oid(12) | Self::WASM) && self.oid >= Oid(crate::FIRST))
    }

    pub(crate) fn trigger_program(&self) -> Result<crate::TriggerProgram> {
        if self.oid == Oid(1291) {
            return Ok(crate::TriggerProgram::SuppressRedundantUpdates);
        }
        if self.prorettype != Oid::TRIGGER || self.prokind != ProcedureKind::Function
            || self.pronargdefaults != 0 || self.proargdefaults.is_some() || self.prosqlbody.is_some()
            || self.pronargs != 0 || !self.proargtypes.is_empty() || self.proretset != 0 {
            return Err(Error::WrongObjectType);
        }
        match (self.prolang, &self.probin) {
            (Self::PLPGSQL, None) => Ok(crate::TriggerProgram::Block(self.prosrc.clone())),
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub(super) fn parameter_modes(&self) -> Result<Option<(Vec<String>, Vec<Oid>)>> {
        let (Some(modes), Some(types)) = (&self.proargmodes, &self.proallargtypes) else {
            return Ok(None);
        };
        let modes = sql_types::postgres::decode_text_array(modes).ok_or(Error::InvalidCatalog)?;
        let types = sql_types::postgres::decode_text_array(types)
            .ok_or(Error::InvalidCatalog)?
            .into_iter()
            .map(|value| value.parse().map(Oid).map_err(|_| Error::InvalidCatalog))
            .collect::<Result<Vec<_>>>()?;
        if modes.len() != types.len() {
            return Err(Error::InvalidCatalog);
        }
        Ok(Some((modes, types)))
    }

    pub(crate) fn argument_names(&self) -> Result<Vec<String>> {
        match &self.proargnames {
            None => Ok(Vec::new()),
            Some(names) => {
                let mut names = sql_types::postgres::decode_text_array(names).ok_or(Error::InvalidCatalog)?;
                if let Some(modes) = &self.proargmodes {
                    let modes = sql_types::postgres::decode_text_array(modes).ok_or(Error::InvalidCatalog)?;
                    if names.len() != modes.len() { return Err(Error::InvalidCatalog); }
                    names = names.into_iter().zip(modes)
                        .filter_map(|(name, mode)| matches!(mode.as_str(), "i" | "b" | "v").then_some(name))
                        .collect();
                }
                if names.len() as i64 != self.pronargs { return Err(Error::InvalidCatalog); }
                Ok(names)
            }
        }
    }
}

pub struct ProcedureCandidate {
    pub signature: Arc<SqlFunction>,
    pub names: Vec<String>,
    pub output_only: Vec<usize>,
}

/// One catalog snapshot supplies both the checked routine and its execution identity.
pub struct BlockFunction {
    pub name: String,
    /// prosrc, empty for a SQL-standard body.
    pub source: String,
    pub standard: bool,
    pub names: Vec<String>,
    pub definition: Arc<SqlFunction>,
    pub role: Oid,
    pub definer: bool,
    pub oid: Oid,
    pub config: Vec<String>,
}

impl Resolver<'_, '_> {
    pub fn extension_exists(self, name: &str) -> Result<bool> {
        Ok(self.reader.lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?.is_some())
    }

    pub fn procedure_name_exists(self, name: &str) -> Result<bool> {
        Ok(!self.reader.procedures_named(name)?.is_empty())
    }

    pub fn function_scan_name(self, oid: Oid, verbose: bool) -> Result<String> {
        let p = self.reader.require::<Proc>(oid)?;
        let name = p.unqualified_label();
        if !verbose { return Ok(name) }
        let schema = self.reader.require::<Namespace>(p.pronamespace)?;
        Ok(format!("{}.{name}", identifier::quote(schema.nspname)))
    }

    pub fn comparison_function(self, oid: Oid) -> Result<Arc<SqlFunction>> {
        self.require_execute(oid)?;
        let def = self.load_function(self.reader.require::<Proc>(oid)?)?;
        if def.args.len() != 2 || def.result.oid() != Oid::BOOL || def.returns_set {
            return Err(Error::InvalidCatalog);
        }
        Ok(def)
    }

    pub fn plpgsql_source(self, oid: Oid) -> Result<String> {
        let row = self.reader.require::<Proc>(oid)?;
        if row.prolang != Proc::PLPGSQL { return Err(Error::InvalidCatalog); }
        Ok(row.prosrc)
    }

    pub fn inline_sql_function(self, oid: Oid) -> Result<Option<(String, Vec<String>, Arc<SqlFunction>)>> {
        let proc = self.reader.require::<Proc>(oid)?;
        if proc.prosecdef != 0 || proc.proconfig.is_some() { return Ok(None); }
        let block = self.block_function(oid)?;
        Ok(Some((self.routine_source(&block)?, block.names, block.definition)))
    }

    /// Render a SQL-standard body with names that resolve to the stored
    /// objects on this search path. Bind the text on the same path.
    pub fn routine_source(self, block: &BlockFunction) -> Result<String> {
        let args = &block.definition.args;
        match &block.definition.body {
            query::FunctionBody::SqlQuery { insert: Some(insert), .. } => self.atomic_insert(insert, args, None),
            query::FunctionBody::SqlQuery { updates, .. } if !updates.is_empty() => self.atomic_statement(updates),
            query::FunctionBody::SqlQuery { select: Some(select), .. } => self.atomic_select(select, args, false),
            _ => Ok(block.source.clone()),
        }
    }

    pub fn block_function(self, oid: Oid) -> Result<BlockFunction> {
        self.require_execute(oid)?;
        let proc = self.reader.require::<Proc>(oid)?;
        let definition = self.load_function(proc.clone())?;
        // An expression without a role boundary belongs to the calling plan.
        if matches!(definition.body, query::FunctionBody::Expression(_)) && definition.routine_call().is_none() {
            return Err(Error::InvalidCatalog);
        }
        let config = proc.function_settings()?;
        Ok(BlockFunction {
            definition,
            oid,
            config,
            definer: proc.prosecdef != 0,
            role: if proc.prosecdef != 0 { proc.proowner } else { self.current_role()? },
            names: proc.argument_names()?,
            standard: proc.prosqlbody.is_some(),
            source: proc.prosrc,
            name: proc.proname,
        })
    }

    pub(crate) fn load_function(self, p: Proc) -> Result<Arc<SqlFunction>> {
        Ok(self.function_definition(p)?.0)
    }

    pub(super) fn parameter_defaults(self, p: &Proc) -> Result<(Vec<query::Expr>, query::codec::References)> {
        match &p.proargdefaults {
            None if p.pronargdefaults == 0 => Ok(Default::default()),
            Some(data) if p.pronargdefaults > 0 && p.pronargdefaults <= p.pronargs => {
                let (values, refs) = query::codec::decode_argument_defaults(data.as_bytes(), &self)
                    .map_err(|_| Error::InvalidCatalog)?;
                if values.len() as i64 != p.pronargdefaults {
                    return Err(Error::InvalidCatalog);
                }
                Ok((values, refs))
            }
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub(crate) fn function_definition(self, p: Proc) -> Result<(Arc<SqlFunction>, query::codec::References)> {
        let (function, mut refs, defaults) = self.function_program(&p)?;
        refs.merge(defaults);
        refs.row_types.extend(function.args.iter().chain([&function.result])
            .filter(|ty| ty.oid() >= Oid(crate::FIRST)).map(|ty| ty.oid()));
        Ok((function, refs))
    }

    /// Keep signature dependencies separate from analyzed expressions until
    /// ALTER has determined which uses require a stable record layout.
    pub(crate) fn function_program(
        self,
        p: &Proc,
    ) -> Result<(
        Arc<SqlFunction>,
        query::codec::References,
        query::codec::References,
    )> {
        if !p.user_defined()
            || !(p.prokind == ProcedureKind::Function
                || (p.prokind == ProcedureKind::Window && p.prolang == Oid(12) && p.proretset == 0)
                || (p.prokind == ProcedureKind::Procedure
                    && matches!(p.prorettype, Oid::VOID | Oid::RECORD)
                    && p.proretset == 0))
            || (p.prosrc.is_empty() && p.prosqlbody.is_none() && p.prolang != Proc::SQL)
            || (!p.prosrc.is_empty() && p.prosqlbody.is_some())
            || (p.prosqlbody.is_some() && (p.prolang != Proc::SQL || !p._body.is_empty())) {
            return Err(Error::InvalidCatalog);
        }
        p.argument_names()?;
        let args = p
            .proargtypes
            .split_ascii_whitespace()
            .map(|s| {
                let oid = Oid(s.parse().map_err(|_| Error::InvalidCatalog)?);
                if let Some(ty) = Oid::as_builtin(oid) { return Ok(ty.sql_type()); }
                let ty = self.reader.require::<TypeDefinition>(oid)?;
                let resolved = self.resolve_type(oid, -1, ty.typcollation)?;
                if !matches!(ty.typtype.as_str(), "c" | "e" | "d") && !ty.is_base_definition()
                    && resolved.record_element().is_none() && resolved.enum_element().is_none() {
                    return Err(Error::InvalidCatalog);
                }
                Ok(resolved)
            })
            .collect::<Result<Vec<_>>>()?;
        let (defaults, default_refs) = self.parameter_defaults(p)?;
        if !SqlFunction::valid_defaults(&args, &defaults) {
            return Err(Error::InvalidCatalog);
        }
        let bytes = p
            .prosqlbody
            .as_deref()
            .map(str::as_bytes)
            .unwrap_or(&p._body);
        let (
            query::codec::RoutineBody {
                result: mut body,
                assertions,
                mut notices,
                atomic,
                cost,
            },
            refs,
        ) = query::codec::decode_body(bytes, &args, &self).map_err(|err| match err {
            query::codec::Error::Catalog(err) => err,
            _ => Error::InvalidCatalog,
        })?;
        match &body {
            query::FunctionBody::Window {implementation,names} => {
                let routine = sql_types::postgres::routines::routine(*implementation).ok_or(Error::InvalidCatalog)?;
                if p.prokind!=ProcedureKind::Window || routine.kind!=ProcedureKind::Window ||
                    p.proargtypes!=argument_vector(routine.args) || p.prorettype!=routine.result || names.len()!=args.len() {
                    return Err(Error::InvalidCatalog);
                }
            }
            _ if p.prokind==ProcedureKind::Window => return Err(Error::InvalidCatalog),
            _=>{}
        }
        for notice in &mut notices {
            for arg in &mut notice.arguments {
                if let sql_types::postgres::NoticeArgument::RowJson { input, fields } = arg {
                    *fields = self.composite_fields(args[*input].oid())?.into_iter()
                        .map(|(name, ty)| (name, ty.base_type().oid())).collect();
                }
            }
        }
        if matches!(&body, query::FunctionBody::Block { .. })
            && (p.prolang != Proc::PLPGSQL || !body.valid_pl_outputs(&args, p.proretset != 0) || !notices.is_empty())
        {
            return Err(Error::InvalidCatalog);
        }
        // ALTER FUNCTION SET can turn a previously inlined quoted expression
        // into a session-dependent call. RESET can reuse its stored expression.
        if (p.proconfig.is_some() || (p.prosecdef != 0 && p.prosqlbody.is_none()))
            && p.prolang == Proc::SQL
            && matches!(body, query::FunctionBody::Expression(_))
        {
            body = query::FunctionBody::SqlQuery {
                result: p.prorettype,
                outputs: Vec::new(),
                updates: Vec::new(),
                select: None,
                insert: None,
            };
        }
        // Named result types follow the relation's current live attributes.
        if let query::FunctionBody::Block { result, outputs, .. }
            | query::FunctionBody::SqlQuery { result, outputs, .. } = &mut body
        {
            if result.as_builtin().is_none() && p.proretset != 0 {
                if !outputs.is_empty() { return Err(Error::InvalidCatalog); }
                *outputs = self.composite_fields(*result)?.into_iter().map(|(name, ty)| (name, ty.oid())).collect();
                if outputs.iter().any(|(_, ty)| ty.as_builtin().is_none()) { return Err(Error::UnsupportedConstraint); }
            }
        }
        if matches!(&body, query::FunctionBody::SqlQuery { outputs, .. } if
                p.prolang != Proc::SQL || (p.proretset == 0 && p.prorettype != Oid::RECORD && !outputs.is_empty()) || !notices.is_empty())
            || matches!(&body, query::FunctionBody::Wasm { .. }) != (p.prolang == Proc::WASM)
            || matches!(&body, query::FunctionBody::Wasm { library, .. } if
                library.is_empty() || Some(library) != p.probin.as_ref() || p.proretset != 0
                || p.proisstrict == 0 || !notices.is_empty())
            || args.len() as i64 != p.pronargs
            || if p.prokind == ProcedureKind::Procedure {
                !Proc::valid_procedure_body(p.prolang, &body)
            } else { body.sql_type().is_none_or(|ty| ty.oid() != p.prorettype) }
        {
            return Err(Error::InvalidCatalog);
        }
        let result = match &body {
            query::FunctionBody::Block { result, .. } | query::FunctionBody::SqlQuery { result, .. }
                if p.proretset == 0 && !result.is_builtin() => {
                match self.domain_type(*result)? {
                    Some(domain) => domain,
                    None => {
                        self.composite_fields(*result)?;
                        sql_types::SqlType::composite(*result).ok_or(Error::InvalidCatalog)?
                    }
                }
            }
            _ => body.sql_type().ok_or(Error::InvalidCatalog)?,
        };
        if let query::FunctionBody::SqlQuery { outputs, .. } = &mut body {
            if result.is_domain() && result.base_type().is_composite() {
                *outputs = self.composite_fields(result.base_type().oid())?.into_iter()
                    .map(|(name, ty)| Ok((name, ty.builtin().ok_or(Error::UnsupportedConstraint)?)))
                    .collect::<Result<_>>()?;
            }
        }
        let result_fields = if p.proretset == 0 && result.is_composite() {
            self.composite_fields(result.oid())?
        } else { Vec::new() };
        let output_name = match (p.parameter_modes()?, &p.proargnames) {
            (Some((modes, _)), Some(names)) => {
                let mut fields = modes
                    .iter()
                    .enumerate()
                    .filter(|(_, mode)| matches!(mode.as_str(), "o" | "b" | "t"));
                match (fields.next(), fields.next()) {
                    (Some((index, _)), None) => sql_types::postgres::decode_text_array(names)
                        .ok_or(Error::InvalidCatalog)?
                        .into_iter()
                        .nth(index)
                        .filter(|name| !name.is_empty()),
                    _ => None,
                }
            }
            _ => None,
        };
        let mut definition = SqlFunction {
            output_name,
            result_fields,
            variadic: p.provariadic,
            language: if p.prolang == Proc::PLPGSQL {
                RoutineLanguage::Procedural(p.prolang)
            } else {
                RoutineLanguage::Sql
            },
            polymorphic: Default::default(),
            parallel: match p.proparallel.as_str() {
                "s" => query::ParallelSafety::Safe,
                "r" => query::ParallelSafety::Restricted,
                "u" => query::ParallelSafety::Unsafe,
                _ => return Err(Error::InvalidCatalog),
            },
            assertions,
            notices,
            defaults,
            atomic,
            cost: cost.unwrap_or(100.0),
            leakproof: p.proleakproof != 0,
            name: p.proname.clone(),
            definer: p.prosecdef != 0,
            owner_rights: Default::default(),
            strict: p.proisstrict != 0,
            volatility: p.provolatile,
            oid: p.oid,
            args,
            result,
            returns_set: p.proretset != 0,
            body,
        };
        definition.owner_rights = self.owner_rights(p, &definition)?;
        Ok((Arc::new(definition), refs, default_refs))
    }

    /// Decide what the session checks on entry to a SECURITY DEFINER body.
    fn owner_rights(self, p: &Proc, def: &SqlFunction) -> Result<query::OwnerRights> {
        let Some(body) = def.standalone_body().filter(|_| def.definer) else { return Ok(Default::default()) };
        let mut calls = body.called_functions();
        for check in &def.assertions {
            calls.extend(check.condition.called_functions());
            calls.extend(check.message.iter().flat_map(|message| message.called_functions()));
        }
        if calls.is_empty() { return Ok(Default::default()); }
        for oid in calls {
            // An internal procedure without a catalog row has no ACL.
            let Some(row) = self.reader.get::<Proc>(oid)? else { continue };
            if row.proacl.is_some() && !self.reader.has_acl(&row, p.proowner, sql_types::postgres::acl::Privileges::EXECUTE, Default::default())? {
                return Ok(query::OwnerRights::Denied(row.prokind.object_type(), row.proname));
            }
        }
        Ok(query::OwnerRights::Granted)
    }

    fn signature(self, schema: Option<&str>, name: &str, args: &str) -> Result<Option<Oid>> {
        self.find_in_path(schema, |ns| {
            Ok(self
                .reader
                .lookup::<Proc>(Proc::SIGNATURE_INDEX, &procedure_key(name, args, ns))?
                .map(|p| p.oid))
        })
    }

    pub fn language_oid(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.reader.lookup::<Language>(Oid(2681), name.as_bytes())?.map(|row| row.oid))
    }

    pub fn access_method_oid(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.reader.lookup::<AccessMethod>(Oid(2651), name.as_bytes())?.map(|row| row.oid))
    }

    pub fn support_oid(self, kind: crate::SupportKind, name: TableName<'_>) -> Result<Oid> {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        self.find_in_path(schema, |ns| kind.lookup(self.reader, &qualified(name.table, ns)))?
            .ok_or_else(|| Error::MissingMember(kind.label(), name.table.into()))
    }

    pub fn typed_function_oid(
        self,
        schema: Option<&str>,
        name: &str,
        args: &[SqlType],
    ) -> Result<Option<Oid>> {
        self.signature(schema, name, &signature_vector(args))
    }

    pub fn function_oid(self, schema: Option<&str>, name: &str, args: &[Oid]) -> Result<Option<Oid>> {
        self.signature(schema, name, &argument_vector(args))
    }

    pub(super) fn visible_function(self, p: &Proc) -> Result<bool> {
        Ok(self.signature(None, &p.proname, &p.proargtypes)? == Some(p.oid))
    }

    pub fn function_name(self, oid: Oid, qualified: bool) -> Result<(Option<String>, String)> {
        let p = self.reader.require::<Proc>(oid)?;
        let schema = if qualified || !self.visible_function(&p)? {
            Some(self.reader.require::<Namespace>(p.pronamespace)?.nspname)
        } else {
            None
        };
        Ok((schema, p.proname))
    }

    fn display_function(self, oid: Oid, qualified: bool) -> Result<String> {
        let (schema, name) = self.function_name(oid, qualified)?;
        let name = identifier::quote(name);
        Ok(match schema {
            Some(schema) => format!("{}.{name}", identifier::quote(schema)),
            None => name,
        })
    }

    pub fn qualified_function_label(self, oid: Oid) -> Result<String> {
        self.display_function(oid, true)
    }

    pub fn function_label(self, oid: Oid) -> Result<String> {
        self.display_function(oid, false)
    }

    pub(super) fn candidate(self, p: Proc) -> Result<Candidate> {
        if p.user_defined() {
            if p.prorettype == Oid::TRIGGER || p.prokind == ProcedureKind::Procedure {
                return Err(Error::WrongObjectType);
            }
            if p.prokind == ProcedureKind::Aggregate {
                let inputs = p.proargtypes.split_ascii_whitespace().map(|s| {
                    self.aggregate_type(Oid(s.parse().map_err(|_| Error::InvalidCatalog)?))
                }).collect::<Result<Vec<_>>>()?;
                return Ok(Candidate::Aggregate {
                    variadic: p.provariadic,
                    function: query::ProcedureRef::aggregate(p.oid, p.provolatile),
                    inputs,
                    result: self.aggregate_type(p.prorettype)?,
                });
            }
            Ok(Candidate::Sql(self.load_function(p)?))
        } else {
            // Internal callback signatures are resolvable by catalog DDL but
            // cannot be called by SQL expressions.
            if p.oid == Proc::PLPGSQL_HANDLER || p.proargtypes.split_ascii_whitespace().any(|arg| arg == "2281") {
                return Err(Error::WrongObjectType);
            }
            Ok(Candidate::Builtin(self.validate_procedure(p)?))
        }
    }

    pub fn function_candidates(
        self,
        schema: Option<&str>,
        name: &str,
        args: &[Option<Oid>],
    ) -> Result<Vec<Candidate>> {
        let known = known_argument_vector(args);
        self.matching_procedures(schema, name, Some(args.len()), known.as_deref())?
            .into_iter()
            .filter(|p| p.prokind != ProcedureKind::Procedure)
            .filter(|p| sql_types::postgres::builtins::procedure::signature(p.oid)
                .is_none_or(|entry| !entry.support_only))
            .map(|p| {
                let mut candidate = self.candidate(p)?;
                if let Candidate::Aggregate { inputs, result, variadic: Oid::INVALID, .. } = &mut candidate {
                    for (input, actual) in inputs.iter_mut().zip(args) {
                        let Some(actual) = actual else {continue};
                        let poly = input.oid();
                        if poly == Oid::ANYELEMENT || (poly == Oid::ANYARRAY && actual.array_element().is_some()) {
                            *input = self.aggregate_type(*actual)?;
                            if result.oid() == poly { *result = input.clone(); }
                        }
                    }
                }
                Ok(candidate)
            })
            .collect()
    }

    pub fn routine_kind(self, oid: Oid) -> Result<ProcedureKind> {
        Ok(self.reader.require::<Proc>(oid)?.prokind)
    }

    pub fn procedure_candidates(
        self,
        schema: Option<&str>,
        name: &str,
        arity: usize,
    ) -> Result<Vec<ProcedureCandidate>> {
        let mut candidates = Vec::new();
        for proc in self.matching_procedures(schema, name, None, None)? {
            if proc.prokind != ProcedureKind::Procedure {
                continue;
            }
            let names = proc
                .proargnames
                .as_deref()
                .map(|data| {
                    sql_types::postgres::decode_text_array(data).ok_or(Error::InvalidCatalog)
                })
                .transpose()?
                .unwrap_or_default();
            let mut signature = self.load_function(proc.clone())?;
            let mut output_only = Vec::new();
            if let Some((modes, types)) = proc.parameter_modes()? {
                for (i, (mode, ty)) in modes.iter().zip(types).enumerate() {
                    if mode == "o" {
                        let def = Arc::make_mut(&mut signature);
                        if i > def.args.len() {
                            return Err(Error::InvalidCatalog);
                        }
                        def.args.insert(i, self.function_type(ty)?);
                        output_only.push(i);
                    }
                }
            }
            if signature.omitted_arguments(arity).is_some()
                || (signature.variadic != Oid::INVALID && arity >= signature.args.len())
            {
                candidates.push(ProcedureCandidate {
                    signature,
                    names,
                    output_only,
                });
            }
        }
        Ok(candidates)
    }

    pub fn sql_procedure(self, oid: Oid) -> Result<Arc<SqlFunction>> {
        let row = self.reader.require::<Proc>(oid)?;
        if row.prokind != ProcedureKind::Procedure { return Err(Error::WrongObjectType); }
        self.require_execute(oid)?;
        self.load_function(row)
    }

    pub fn functions_in_schemas(self, schemas: &[&str], target: sql_types::postgres::routines::RoutineTarget) -> Result<Vec<Oid>> {
        let mut namespaces = std::collections::BTreeSet::new();
        for &name in schemas {
            let ns = self.reader.acl_object(AclKind::Schema, name)?;
            self.searchable(ns, name, true)?;
            namespaces.insert(ns);
        }
        Ok(self.reader.all::<Proc>()?.into_iter()
            .filter(|p| target.grants(p.prokind)
                && namespaces.contains(&p.pronamespace))
            .map(|p| p.oid)
            .collect())
    }

    pub fn routine_strict(self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<Proc>(oid)?.proisstrict != 0)
    }

    pub fn routine_support(self, oid: Oid) -> Result<Oid> {
        Ok(self.reader.require::<Proc>(oid)?.prosupport)
    }

    pub fn routine_parallel_safe(self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<Proc>(oid)?.proparallel == "s")
    }

    pub fn procedure_language(self, oid: Oid) -> Result<Oid> {
        Ok(self.reader.require::<Proc>(oid)?.prolang)
    }

    pub fn routine_result_and_volatility(
        self,
        oid: Oid,
    ) -> Result<(Oid, sql_types::postgres::routines::Volatility)> {
        let row = self.reader.require::<Proc>(oid)?;
        Ok((row.prorettype, row.provolatile))
    }

    pub fn procedure_oids(self, schema: Option<&str>, name: &str) -> Result<Vec<Oid>> {
        Ok(self
            .matching_procedures(schema, name, None, None)?
            .into_iter()
            .map(|p| p.oid)
            .collect())
    }

    pub(super) fn procedure_label(self, oid: Oid) -> Result<String> {
        let Some(p) = self.reader.get::<Proc>(oid)? else {
            return Ok(oid.to_string());
        };
        let visible = self.procedure_oids(None, &p.proname)?;
        if visible == [oid] {
            return Ok(p.unqualified_label());
        }
        let name = identifier::quote(p.proname);
        let ns = self.reader.require::<Namespace>(p.pronamespace)?;
        Ok(format!("{}.{name}", identifier::quote(ns.nspname)))
    }

    fn matching_procedures(
        self,
        schema: Option<&str>,
        name: &str,
        arity: Option<usize>,
        known: Option<&str>,
    ) -> Result<Vec<Proc>> {
        let mut path = Vec::new();
        for namespace in self.path.lookup(schema.unwrap_or_default()) {
            let Some(ns) = self.reader.namespace(namespace)? else {
                if schema.is_some() {
                    return Err(Error::SchemaNotFound);
                }
                continue;
            };
            if !self.searchable(ns, namespace, schema.is_some())? { continue; }
            // Even an exact match can be ambiguous with a defaulted
            // overload. Only the pinned builtin registry has no defaults.
            if path.is_empty() && ns == PG_CATALOG {
                if let Some(signature) = known {
                    let key = procedure_key(name, signature, ns);
                    if let Some(row) = self.reader.lookup::<Proc>(Proc::SIGNATURE_INDEX, &key)? {
                        if !row.user_defined() {
                            return Ok(vec![row]);
                        }
                    }
                }
            }
            path.push(ns);
        }
        // The first schema providing a given signature hides only that
        // signature. Other overloads stay eligible for implicit coercion.
        let mut rows = self.reader.procedures_named(name)?;
        rows.retain(|p| {
            arity.is_none_or(|n| {
                let count = n as i64;
                (count >= p.pronargs - p.pronargdefaults
                    && (count <= p.pronargs || p.provariadic != Oid::INVALID))
                    || sql_types::postgres::routines::routine(p.oid)
                        .is_some_and(|routine| routine.default_integer(n).is_some())
            })
                && path.contains(&p.pronamespace)
        });
        if rows.first().is_none_or(|first| rows.iter().all(|p| p.pronamespace == first.pronamespace)) {
            return Ok(rows);
        }

        // Extract in search order. A repeated namespace cannot contribute
        // its rows twice. Overloads in the same namespace remain ambiguous.
        let mut visible = Vec::with_capacity(rows.len());
        let mut seen = std::collections::BTreeMap::new();
        let mut signature = String::new();
        for ns in path {
            for row in rows.extract_if(.., |row| row.pronamespace == ns) {
                signature.clear();
                for arg in row.proargtypes.split_ascii_whitespace().take(arity.unwrap_or(usize::MAX)) {
                    if !signature.is_empty() {
                        signature.push(' ');
                    }
                    signature.push_str(arg);
                }
                if let Some(&owner) = seen.get(&signature) {
                    if owner != ns {
                        continue;
                    }
                } else {
                    seen.insert(std::mem::take(&mut signature), ns);
                }
                visible.push(row);
            }
            if rows.is_empty() {
                break;
            }
        }
        Ok(visible)
    }

    pub fn class_dependents(self, oid: Oid) -> Result<Vec<String>> {
        let mut objects = Vec::new();
        for row in self.reader.incoming(ObjectAddress::opclass(oid))? {
            let dep = row.edge()?.dependent;
            if dep.class_id == Class::DEF.oid {
                let name = self.relation_label(dep.object_id)?.ok_or(Error::InvalidCatalog)?;
                objects.push(format!("table {name}"));
            }
        }
        Ok(objects)
    }

    pub fn operator_label(self, oid: Oid) -> Result<String> {
        let op = self.reader.require::<Operator>(oid)?;
        let ns = self.reader.require::<Namespace>(op.oprnamespace)?;
        let schema = if self.operator_oid(None, &op.oprname, op.oprleft, op.oprright)? == Some(oid) {
            String::new()
        } else {
            format!("{}.", identifier::quote(ns.nspname))
        };
        Ok(format!("operator {schema}{}({},{})", op.oprname,
            if op.oprleft == Oid::INVALID { "NONE".to_owned() } else { self.format_type(op.oprleft, None)? },
            self.format_type(op.oprright, None)?))
    }

    fn member_class(self, member: ObjectAddress) -> Result<(Oid, String)> {
        let owner = self.reader.outgoing(member)?.into_iter()
            .find(|d| d.refclassid == OperatorClass::DEF.oid).ok_or(Error::InvalidCatalog)?;
        let class = self.reader.require::<OperatorClass>(owner.refobjid)?;
        let ns = self.reader.require::<Namespace>(class.opcnamespace)?;
        let method = crate::IndexMethod::from_oid(class.opcmethod)?;
        let schema = if self.operator_class_oid(method, TableName { schema: "", table: &class.opcname })? == Some(class.oid) {
            String::new()
        } else {
            format!("{}.", identifier::quote(ns.nspname))
        };
        Ok((class.oid, format!("operator class {schema}{} for access method {}", identifier::quote(class.opcname), method.name())))
    }

    pub fn operator_dependents(self, oid: Oid) -> Result<Vec<String>> {
        let mut objects = Vec::new();
        for dep in self.reader.incoming(ObjectAddress::whole(Operator::DEF.oid, oid))? {
            let member = dep.edge()?.dependent;
            if member.class_id == AccessOperator::DEF.oid {
                objects.push(self.member_class(member)?.1);
            } else if member.class_id == Rewrite::DEF.oid {
                let rule = self.reader.require::<Rewrite>(member.object_id)?;
                let name = self.relation_label(rule.ev_class)?.ok_or(Error::InvalidCatalog)?;
                objects.push(format!("view {name}"));
            }
        }
        Ok(objects)
    }

    pub(crate) fn default_label(self, value: &DefaultExpr) -> Result<String> {
        let key = (i64::from(value.adrelid) << 16) | value.adnum;
        let attr = self.reader.require::<Attribute>(key)?;
        let relation = self.relation_label(value.adrelid)?.ok_or(Error::InvalidCatalog)?;
        let prefix = if attr.attgenerated.is_empty() { "default value for " } else { "" };
        Ok(format!("{prefix}column {} of table {relation}", identifier::quote(attr.attname)))
    }

    pub fn function_dependents(self, oid: Oid) -> Result<Vec<Dependent>> {
        let mut objects = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let relation = |id| self.relation_label(id)?.ok_or(Error::InvalidCatalog);
        for dep in self.reader.incoming(ObjectAddress::procedure(oid))? {
            let object = dep.edge()?.dependent;
            let id = object.object_id;
            let mut dependents = Vec::new();
            let label = match object.class_id {
                class if class == Class::DEF.oid => {
                    let kind = match self.reader.require::<Class>(id)?.relkind.as_str() {
                        "i" => "index",
                        _ => "table",
                    };
                    format!("{kind} {}", relation(id)?)
                }
                class if class == Proc::DEF.oid =>
                    format!("function {}", self.object_name(Oid::REGPROCEDURE, id)?),
                class if class == Trigger::DEF.oid => {
                    let trigger = self.reader.require::<Trigger>(id)?;
                    format!("trigger {} on table {}", identifier::quote(trigger.tgname), relation(trigger.tgrelid)?)
                }
                class if class == Cast::DEF.oid => self.cast_label(id)?,
                class if class == Operator::DEF.oid => {
                    dependents = self.operator_dependents(id)?;
                    self.operator_label(id)?
                }
                class if class == AccessProcedure::DEF.oid => {
                    let (class, label) = self.member_class(object)?;
                    dependents = self.class_dependents(class)?;
                    label
                }
                class if class == Rewrite::DEF.oid => {
                    let rule = self.reader.require::<Rewrite>(id)?;
                    format!("view {}", relation(rule.ev_class)?)
                }
                class if class == TypeDefinition::DEF.oid => {
                    dependents = self.type_dependents(id)?;
                    format!("type {}", self.format_type(id, None)?)
                }
                class if class == DefaultExpr::DEF.oid => {
                    let value = self.reader.require::<DefaultExpr>(id)?;
                    self.default_label(&value)?
                }
                class if class == Constraint::DEF.oid => {
                    let check = self.reader.require::<Constraint>(id)?;
                    let name = identifier::quote(check.conname);
                    if check.contypid != Oid::INVALID {
                        format!("constraint {name}")
                    } else {
                        format!("constraint {name} on table {}", relation(check.conrelid)?)
                    }
                }
                _ => return Err(Error::InvalidCatalog),
            };
            if seen.insert(label.clone()) {
                objects.push(Dependent::from(label.clone()));
            }
            for object in dependents {
                if seen.insert(object.clone()) {
                    objects.push(Dependent { object, via: Some(label.clone()) });
                }
            }
        }
        Ok(objects)
    }
}
