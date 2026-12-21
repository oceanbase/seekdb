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
use sql_types::SqlType;
use std::sync::Arc;

pub(crate) struct CallSignature {
    types: Vec<Oid>,
    pub(crate) names: Vec<String>,
    pub(crate) outputs: Vec<(String, Oid)>,
}

impl Proc {
    pub(super) fn unqualified_label(&self) -> String {
        // Additional overloads may exist outside the local seed. Apply that
        // information only to a builtin still bearing its original name.
        if self.pronamespace == PG_CATALOG
            && sql_types::postgres::builtins::procedure::signature(self.oid)
                .is_some_and(|entry| entry.name == self.proname)
        {
            return sql_types::postgres::routines::procedure_label(self.oid).into_owned();
        }
        identifier::quote(self.proname.clone())
    }

    pub(crate) const SQL: Oid = Oid(14);
    pub(crate) const PLPGSQL: Oid = Oid(14534);
    pub(crate) const PLPGSQL_HANDLER: Oid = Oid(13808);

    pub(crate) fn user_defined(&self) -> bool {
        matches!(self.prolang, Self::SQL | Self::PLPGSQL)
    }

    pub(crate) fn trigger_program(&self) -> Result<crate::TriggerProgram> {
        if self.prolang != Self::PLPGSQL || self.prorettype != Oid::TRIGGER
            || self.pronargdefaults != 0 || self.proargdefaults.is_some() || self.prosqlbody.is_some()
            || self.pronargs != 0 || !self.proargtypes.is_empty() || self.proretset != 0 {
            return Err(Error::WrongObjectType);
        }
        serde_json::from_slice(&self._body).map_err(|_| Error::InvalidCatalog)
    }

    /// pg_proc stores names in declaration order, but call positions and
    /// defaults count only IN, INOUT and VARIADIC parameters.
    pub(crate) fn parameters(&self) -> Result<impl Iterator<Item = (char, String, Oid)>> {
        use sql_types::postgres::decode_text_array;
        let inputs = self.proargtypes.split_ascii_whitespace()
            .map(|id| id.parse().map(Oid).map_err(|_| Error::InvalidCatalog))
            .collect::<Result<Vec<_>>>()?;
        let count = inputs.len();
        if count as i64 != self.pronargs { return Err(Error::InvalidCatalog); }
        let (types, modes) = match (&self.proallargtypes, &self.proargmodes) {
            (None, None) => (inputs, vec!['i'; count]),
            (Some(types), Some(modes)) => {
                let types = decode_text_array(types).ok_or(Error::InvalidCatalog)?
                    .iter().map(|id| id.parse().map(Oid).map_err(|_| Error::InvalidCatalog))
                    .collect::<Result<Vec<_>>>()?;
                let modes = decode_text_array(modes).ok_or(Error::InvalidCatalog)?
                    .iter().map(|m| match m.as_bytes() {
                        [mode @ (b'i' | b'o' | b'b' | b'v' | b't')] => Ok(char::from(*mode)),
                        _ => Err(Error::InvalidCatalog),
                    }).collect::<Result<Vec<_>>>()?;
                if types.len() != modes.len() || types.iter().zip(&modes)
                    .filter(|(_, mode)| !matches!(mode, 'o' | 't')).map(|(ty, _)| ty).ne(&inputs) {
                    return Err(Error::InvalidCatalog);
                }
                (types, modes)
            }
            _ => return Err(Error::InvalidCatalog),
        };
        let names = match &self.proargnames {
            None => vec![String::new(); types.len()],
            Some(names) => decode_text_array(names).filter(|n| n.len() == types.len())
                .ok_or(Error::InvalidCatalog)?,
        };
        Ok(modes.into_iter().zip(names).zip(types)
            .map(|((mode, name), ty)| (mode, name, ty)))
    }

    pub(crate) fn call_signature(&self) -> Result<CallSignature> {
        let parameters = self.parameters()?;
        let mut types = Vec::with_capacity(self.pronargs as usize);
        let mut names = Vec::with_capacity(self.pronargs as usize);
        let mut outputs = Vec::new();
        for (mode, name, ty) in parameters {
            if matches!(mode, 'o' | 't') {
                outputs.push((name, ty));
                continue;
            }
            if mode == 'b' {
                outputs.push((name.clone(), ty));
            }
            types.push(ty);
            names.push(name);
        }
        Ok(CallSignature { types, names, outputs })
    }
}

impl Resolver<'_, '_> {
    pub fn session_function(self, oid: Oid) -> Result<(String, Arc<SqlFunction>)> {
        self.require_execute(oid)?;
        let proc = self.reader.require::<Proc>(oid)?;
        let function = self.function_header(&proc)?.0;
        if matches!(function.body, query::FunctionBody::Expression(_)) { return Err(Error::InvalidCatalog); }
        Ok((proc.prosrc, function))
    }

    pub(crate) fn load_function(mut self, p: Proc) -> Result<Arc<SqlFunction>> {
        let mut function = self.function_header(&p)?.0;
        if matches!(function.body, query::FunctionBody::Query { scalar: true, .. }) {
            // Suppress nested expansion while resolving a quoted name. A
            // newly visible SQL callee may itself refer to this function.
            if let Some(bind) = self.reader.routine_binder.take() {
                let public = [String::from("public")];
                let resolver = if self.path.is_internal() {
                    self.with_search_path(SearchPath::new(&public, ""))
                } else {
                    self
                };
                if let Some(mut expr) = bind(resolver, &p.prosrc, &function) {
                    if self.projected.is_some() {
                        let current = Self { projected: None, ..self };
                        query::codec::project_routine_expression(&mut expr, &function.args, &current, &self)
                            .map_err(|_| Error::InvalidCatalog)?;
                    }
                    Arc::make_mut(&mut function).body = query::FunctionBody::Expression(Box::new(expr));
                }
            }
        }
        Ok(function)
    }

    pub(super) fn parameter_defaults(self, p: &Proc) -> Result<(Vec<query::Expr>, query::codec::References)> {
        match &p.proargdefaults {
            None if p.pronargdefaults == 0 => Ok(Default::default()),
            Some(data) if p.pronargdefaults > 0 && p.pronargdefaults <= p.pronargs => {
                // A corrupt or circular default must never recurse through
                // function headers without a bound.
                if self.default_depth >= crate::MAX_DEFAULT_DEPTH {
                    return Err(Error::InvalidCatalog);
                }
                let nested = Self { default_depth: self.default_depth + 1, ..self };
                let (values, refs) = query::codec::decode_argument_defaults(data.as_bytes(), &nested)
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
            .chain(function.outputs.iter().map(|(_, ty)| ty))
            .filter(|ty| ty.oid() >= Oid(crate::FIRST)).map(|ty| ty.oid()));
        Ok((function, refs))
    }

    /// Keep signature dependencies separate from analyzed expressions until
    /// ALTER has determined which uses require a stable record layout.
    pub(crate) fn function_program(self, p: &Proc) -> Result<(Arc<SqlFunction>, query::codec::References, query::codec::References)> {
        let (function, mut refs, defaults) = self.function_header(p)?;
        if let query::FunctionBody::Query { stored: Some(data), .. } = &function.body {
            let (_, query_refs) = query::codec::decode_routine_query(data.as_str(), &function.args, &self)
                .map_err(|_| Error::InvalidCatalog)?;
            refs.merge(query_refs);
        }
        Ok((function, refs, defaults))
    }

    // A call site only needs the callee's signature and executable body.
    // Walk stored SELECTs when planning them or validating their own edges.
    fn function_header(self, p: &Proc) -> Result<(Arc<SqlFunction>, query::codec::References, query::codec::References)> {
        if !p.user_defined() || p.prokind != ProcedureKind::Function || p.prosrc.is_empty() != p.prosqlbody.is_some()
            || (p.prosqlbody.is_some() && (p.prolang != Proc::SQL || !p._body.is_empty())) {
            return Err(Error::InvalidCatalog);
        }
        let CallSignature { types, names, mut outputs } = p.call_signature()?;
        let single = outputs.len() == 1;
        for (i, (name, _)) in outputs.iter_mut().enumerate() {
            if name.is_empty() {
                *name = if single { p.proname.clone() } else { format!("column{}", i + 1) };
            }
        }
        let variadic = (p.provariadic != Oid::INVALID).then_some(p.provariadic);
        let signature_type = |oid: Oid| {
            if oid.is_builtin() {
                return Ok(oid.sql_type());
            }
            let ty = self.resolve_type(oid, -1, Oid::INVALID)?;
            if !ty.is_composite() && !ty.is_named_enum() && ty.record_element().is_none() {
                return Err(Error::InvalidCatalog);
            }
            Ok(ty)
        };
        let args = types.into_iter().map(signature_type).collect::<Result<Vec<_>>>()?;
        let outputs = outputs.into_iter().map(|(name, oid)| Ok((name, signature_type(oid)?)))
            .collect::<Result<Vec<_>>>()?;
        if (outputs.len() == 1 && outputs[0].1.oid() != p.prorettype)
            || (outputs.len() > 1 && p.prorettype != Oid::RECORD)
        {
            return Err(Error::InvalidCatalog);
        }
        let (defaults, default_refs) = self.parameter_defaults(p)?;
        if !SqlFunction::valid_defaults(&args, &defaults) {
            return Err(Error::InvalidCatalog);
        }
        let bytes = p.prosqlbody.as_deref().map(str::as_bytes).unwrap_or(&p._body);
        let (query::codec::RoutineBody { result: body, notices, atomic }, refs) =
            query::codec::decode_body_header(bytes, &args, &self).map_err(|err| match err {
                query::codec::Error::Catalog(err) => err,
                _ => Error::InvalidCatalog,
            })?;
        if (matches!(&body, query::FunctionBody::Block { outputs, .. } if
                p.prolang != Proc::PLPGSQL || (p.proretset != 0) == outputs.is_empty() || p.provolatile != Volatility::Volatile || !notices.is_empty()))
            || matches!(&body, query::FunctionBody::Query { stored, scalar, .. }
                if p.prolang != Proc::SQL || stored.is_some() != p.prosqlbody.is_some()
                    || (*scalar && (stored.is_some() || p.proretset != 0)))
            || (p.prolang == Proc::SQL && p.prosqlbody.is_none() && matches!(body, query::FunctionBody::Expression(_)))
            || args.len() as i64 != p.pronargs
            || body.result_oid() != Some(p.prorettype)
        {
            return Err(Error::InvalidCatalog);
        }
        let result = signature_type(p.prorettype)?;
        let composite = result.is_composite().then(|| self.composite_fields(result.oid())).transpose()?;
        Ok((Arc::new(SqlFunction {
            composite, notices, defaults, atomic, names, outputs, variadic, name: p.proname.clone(), namespace: p.pronamespace,
            strict: p.proisstrict != 0,
            volatility: p.provolatile,
            oid: p.oid,
            args,
            result,
            returns_set: p.proretset != 0,
            body,
        }), refs, default_refs))
    }

    fn signature(self, schema: Option<&str>, name: &str, args: &str) -> Result<Option<Oid>> {
        self.find_in_path(schema, |ns| {
            Ok(self
                .reader
                .lookup::<Proc>(Proc::SIGNATURE_INDEX, &procedure_key(name, args, ns))?
                .map(|p| p.oid))
        })
    }

    pub fn support_oid(self, kind: crate::SupportKind, name: TableName<'_>) -> Result<Oid> {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        self.find_in_path(schema, |ns| kind.lookup(self.reader, &qualified(name.table, ns)))?
            .ok_or_else(|| Error::MissingMember(kind.label(), name.table.into()))
    }

    pub fn callback_oid(self, name: TableName<'_>, args: &str, result: Oid) -> Result<Oid> {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        let oid = self.signature(schema, name.table, args)?
            .ok_or_else(|| Error::MissingMember("function", name.table.into()))?;
        let row = self.reader.require::<Proc>(oid)?;
        if row.user_defined() || row.prorettype != result {
            return Err(Error::WrongObjectType);
        }
        Ok(oid)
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

    pub fn function_label(self, oid: Oid) -> Result<String> {
        let p = self.reader.require::<Proc>(oid)?;
        if self.visible_function(&p)? {
            Ok(identifier::quote(p.proname))
        } else {
            let schema = self.reader.require::<Namespace>(p.pronamespace)?;
            Ok(format!(
                "{}.{}",
                identifier::quote(schema.nspname),
                identifier::quote(p.proname)
            ))
        }
    }

    fn candidate(self, p: Proc) -> Result<Candidate> {
        if p.user_defined() {
            if p.prorettype == Oid::TRIGGER {
                return Err(Error::WrongObjectType);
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
        let known = args
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()
            .map(|v| argument_vector(&v));
        self.matching_procedures(schema, name, Some(args.len()), known.as_deref())?
            .into_iter()
            .filter(|p| sql_types::postgres::builtins::procedure::signature(p.oid)
                .is_none_or(|entry| !entry.support_only))
            .map(|p| self.candidate(p))
            .collect()
    }

    pub fn functions_in_schemas(self, schemas: &[&str]) -> Result<Vec<Oid>> {
        let mut namespaces = std::collections::BTreeSet::new();
        for &name in schemas {
            let ns = self.reader.acl_object(AclKind::Schema, name)?;
            self.searchable(ns, name, true)?;
            namespaces.insert(ns);
        }
        Ok(self.reader.all::<Proc>()?.into_iter()
            .filter(|p| p.prokind != ProcedureKind::Procedure && namespaces.contains(&p.pronamespace))
            .map(|p| p.oid)
            .collect())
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
                count >= p.pronargs - p.pronargdefaults
                    && (count <= p.pronargs || p.provariadic != Oid::INVALID)
            })
                && path.contains(&p.pronamespace)
        });
        rows.sort_by_key(|p| path.iter().position(|ns| *ns == p.pronamespace));
        // Resolve calls after mapping names and expanding variadics. Filtering
        // here would let an inapplicable earlier overload hide a valid one.
        if arity.is_some() { return Ok(rows); }
        let mut seen = std::collections::BTreeMap::new();
        rows.retain(|p| {
            let signature = p.proargtypes.clone();
            *seen.entry(signature).or_insert(p.pronamespace) == p.pronamespace
        });
        Ok(rows)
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
            self.format_type(op.oprleft, None)?, self.format_type(op.oprright, None)?))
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
        // Stored SQL calls can form cycles. Follow each caller once while
        // retaining its immediate parent for DROP RESTRICT diagnostics.
        let mut functions = std::collections::BTreeSet::from([oid]);
        let mut pending = self.reader.incoming(ObjectAddress::procedure(oid))?
            .into_iter().rev().map(|dep| (dep, None)).collect::<Vec<_>>();
        while let Some((dep, via)) = pending.pop() {
            let object = dep.edge()?.dependent;
            let id = object.object_id;
            let mut dependents = Vec::new();
            let label = match object.class_id {
                class if class == Proc::DEF.oid => {
                    if !functions.insert(id) { continue; }
                    let label = format!("function {}", self.object_name(Oid::REGPROCEDURE, id)?);
                    pending.extend(self.reader.incoming(object)?.into_iter().rev()
                        .map(|dep| (dep, Some(label.clone()))));
                    label
                }
                class if class == Class::DEF.oid => {
                    let kind = match self.reader.require::<Class>(id)?.relkind.as_str() {
                        "i" => "index",
                        _ => "table",
                    };
                    format!("{kind} {}", relation(id)?)
                }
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
                    format!(
                        "constraint {} on table {}",
                        identifier::quote(check.conname),
                        relation(check.conrelid)?
                    )
                }
                _ => return Err(Error::InvalidCatalog),
            };
            if seen.insert(label.clone()) {
                objects.push(Dependent { object: label.clone(), via });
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
