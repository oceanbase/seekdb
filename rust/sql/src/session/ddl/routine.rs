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

mod atomic;
mod record;
use super::{table_name, Ddl, Notices, Session};
use catalog::{FunctionDefinition, Oid, Resolver};
use ddl::DropBehavior;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::{ProcedureKind, Volatility}, SqlType};
use parser::RoutineTarget;

pub(super) use crate::ddl::signature_type;

fn argument_type(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    allow_polymorphic: bool,
) -> error::Result<SqlType> {
    if allow_polymorphic {
        if let Some(oid) = crate::ddl::declared_type_oid(resolver, node)?.filter(|oid| oid.family().is_some()) {
            return Ok(oid.sql_type());
        }
    }
    signature_type(resolver, node)
}

fn referenced_column_type(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    parameter: bool,
    notices: &mut Notices,
) -> error::Result<Option<SqlType>> {
    let Some((schema, table, field)) = node.column_type_reference() else {
        return Ok(None);
    };
    let name = catalog::TableName { schema: schema.unwrap_or_default(), table };
    let label = schema.map_or_else(|| table.to_owned(), |schema| format!("{schema}.{table}"));
    let Some(relation) = resolver.relation(name)? else {
        if let Some(schema) = schema {
            if resolver.namespace_oid(schema)?.is_none() {
                return Err(Diagnostic::error(SqlState::INVALID_SCHEMA_NAME,
                    format!(r#"schema "{schema}" does not exist"#)).into());
            }
        }
        return Err(Diagnostic::error(SqlState::UNDEFINED_TABLE,
            format!(r#"relation "{label}" does not exist"#)).into());
    };
    let row_type = resolver.type_oid(Some(relation.name().schema), table)?
        .ok_or_else(sql_error::unsupported)?;
    let Some((_, ty)) = resolver.composite_fields(row_type)?.into_iter().find(|(name, _)| name == field) else {
        let error = Diagnostic::error(SqlState::UNDEFINED_COLUMN,
            format!(r#"column "{field}" of relation "{table}" does not exist"#));
        return Err(if parameter { error.at_offset(node.span().start).into() } else { error.into() });
    };
    let oid = ty.oid();
    notices.push((SqlState::SUCCESSFUL_COMPLETION,
        format!("type reference {label}.{field}%TYPE converted to {}", resolver.format_type(oid, None)?)));
    match oid.as_builtin() {
        Some(builtin) if !builtin.pseudo() => Ok(Some(builtin.sql_type())),
        None if ty.is_composite() => Ok(Some(ty)),
        _ => Err(sql_error::unsupported()),
    }
}

fn function_volatility(value: &parser::FunctionVolatility) -> Volatility {
    match value {
        parser::FunctionVolatility::Immutable => Volatility::Immutable,
        parser::FunctionVolatility::Stable => Volatility::Stable,
        parser::FunctionVolatility::Volatile => Volatility::Volatile,
    }
}

pub(super) fn resolve_function(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    args: &[SqlType],
    kind: RoutineTarget,
    omitted_signature: bool,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<Option<catalog::Oid>> {
    resolve_routine(resolver, name, args, omitted_signature, if_exists, notices, kind, &[])
}

pub(super) fn resolve_routine(
    resolver: Resolver<'_, '_>, name: catalog::TableName<'_>, args: &[SqlType],
    omitted_signature: bool, if_exists: bool, notices: &mut Notices,
    target: RoutineTarget, nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let kind = match target {
        RoutineTarget::Function => "function",
        RoutineTarget::Aggregate => "aggregate",
        RoutineTarget::Procedure => "procedure",
        RoutineTarget::Routine => "routine",
    };
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let types = args
        .iter()
        .map(|t| resolver.format_type(t.oid(), None))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let qualified = schema.map_or_else(|| name.table.to_owned(), |ns| format!("{ns}.{}", name.table));
    let signature = if target == RoutineTarget::Aggregate && args.is_empty() { "*" } else { &types };
    let label = format!("{kind} {qualified}({signature})");
    let oid = if omitted_signature {
        match resolver.procedure_oids(schema, name.table)?.as_slice() {
            [] => None,
            [oid] => Some(*oid),
            _ => {
                let mut report = Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"{kind} name "{qualified}" is not unique"#));
                report.hint = Some(format!("Specify the argument list to select the {kind} unambiguously."));
                return Err(report.into());
            }
        }
    } else {
        resolver.typed_function_oid(schema, name.table, args)?
    };
    let Some(oid) = oid else {
        if if_exists {
            let types = nodes.iter().zip(args).map(|((_, node), ty)| {
                super::type_drop::signature_label(resolver, node, ty.oid())
            }).collect::<Result<Vec<_>, _>>()?.join(",");
            let label = format!("{kind} {qualified}({types})");
            notices.push((
                SqlState::SUCCESSFUL_COMPLETION,
                format!("{label} does not exist, skipping"),
            ));
            return Ok(None);
        }
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            if omitted_signature {
                format!(r#"could not find a {kind} named "{qualified}""#)
            } else {
                format!("{label} does not exist")
            },
        )
        .into());
    };
    let actual = resolver.routine_kind(oid)?;
    let matches = match target {
        RoutineTarget::Routine => true,
        RoutineTarget::Procedure => actual == ProcedureKind::Procedure,
        RoutineTarget::Aggregate => actual == ProcedureKind::Aggregate,
        RoutineTarget::Function => matches!(actual, ProcedureKind::Function | ProcedureKind::Window),
    };
    if !matches {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{qualified}({types}) is not a {kind}")).into());
    }
    Ok(Some(oid))
}

pub(super) fn check_routine_kind(
    resolver: Resolver<'_, '_>, oid: catalog::Oid, kind: RoutineTarget, grant: bool,
) -> error::Result<()> {
    let actual = resolver.routine_kind(oid)?;
    let matches = if grant { kind.grants(actual) } else { kind.accepts(actual) };
    if !matches {
        let kind = kind.label();
        let name = resolver.object_name(catalog::Oid::REGPROCEDURE, oid)?;
        let article = if kind == "aggregate" { "an" } else { "a" };
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is not {article} {kind}")).into());
    }
    Ok(())
}

pub(super) fn function_reference(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    grant_function(resolver, reference, RoutineTarget::Function, notices)
}

pub(super) fn grant_function(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    kind: RoutineTarget,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    let name = super::opclass::object_name(&reference.name)?;
    let omitted = reference.args.is_none();
    let args = reference.args.unwrap_or_default().into_iter()
        .map(|node| signature_type(resolver, node))
        .collect::<error::Result<Vec<_>>>()?;
    let oid = resolve_function(resolver, name, &args, RoutineTarget::Routine, omitted, false, notices)?
        .ok_or_else(sql_error::unsupported)?;
    check_routine_kind(resolver, oid, kind, true)?;
    Ok(oid)
}

impl Session {
    fn routine_statement<'sql>(
        &self, source: &'sql [u8], names: &[String], args: &[SqlType],
    ) -> error::Result<(crate::ParsedStatement<'sql>, Vec<usize>)> {
        let mut parsed = crate::session::parse(source, self.compile_settings())?;
        let count = parsed.parameter_count().map_err(|_| sql_error::unsupported())? as usize;
        let slots = if count == 0 {
            let locals = names.iter().map(|name| parser::LocalName::Value(name)).collect::<Vec<_>>();
            parsed.bind_locals(&locals)?
        } else if count <= args.len() {
            (0..count).collect()
        } else {
            return Err(sql_error::unsupported());
        };
        Ok((parsed, slots))
    }

    /// SQL string bodies are checked at definition time and resolved again
    /// under the caller's snapshot and privileges. Coerce before lowering,
    /// preserving the declared result type even for an empty input.
    pub(super) fn function_query(
        &self, access: &crate::session::Access<'_>, source: &[u8], routine: &str, names: &[String],
        args: &[SqlType], result: &SqlType,
        call: Option<(&[values::ScalarValue], executor::ExecContext<'_>)>,
        mut rows: Option<&mut Vec<Vec<values::ScalarValue>>>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<Option<values::ScalarValue>> {
        use binding::state::{Binder, Parameters};
        let mut parsed = crate::session::parse(source, self.compile_settings())?;
        // SQL body references prefer actual input columns over parameters.
        // Resolve qualified arguments and record members in the same order
        // during definition and execution, without substituting SQL text.
        let resolver = access.resolver()?;
        let layouts = args.iter().zip(names).map(|(ty, name)| {
            if !name.is_empty() && ty.base_type().is_composite() {
                resolver.composite_fields(ty.base_type().oid())
            } else {
                Ok(Vec::new())
            }
        }).collect::<Result<Vec<_>, _>>()?;
        let slots = parsed.bind_external_parameters(parser::NameConflict::PreferColumn, |path| {
            let path = match path {
                [prefix, rest @ ..] if *prefix == routine && !rest.is_empty() => rest,
                _ => path,
            };
            let (name, rest) = path.split_first()?;
            let index = name.strip_prefix('$').and_then(|n| n.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1)).filter(|&n| n < args.len())
                .or_else(|| names.iter().position(|n| n == name))?;
            match rest {
                [] => Some((index, None)),
                [field] => Some((index, Some(layouts.get(index)?.iter().position(|(n, _)| n == field)?))),
                _ => None,
            }
        })?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let params = slots.iter().map(|&(i, field)| Some(match field {
            Some(slot) => layouts[i][slot].1.clone(),
            None => args[i].clone(),
        })).collect::<Vec<_>>();
        let invocation = if let Some((values, control)) = call {
            let mut inputs = Vec::with_capacity(slots.len());
            for (i, field) in slots {
                let value = &values[i];
                inputs.push(match field {
                    Some(slot) if !value.is_null() => {
                        let fields = layouts[i].iter().map(|(_, ty)| ty.clone()).collect();
                        scalar::record::expand(value, fields)?.get(slot).cloned().ok_or_else(sql_error::invalid_row)?
                    }
                    _ => value.clone(),
                });
            }
            Some((inputs, control))
        } else { None };
        let execution = invocation.as_ref().map(|(values, control)| (values.as_slice(), *control));
        let common;
        let scope;
        let body;
        let (access, query) = if query.node.requires_cte_materialization() {
            common = self.function_definitions(access, query, Parameters::Prepared(&params),
                execution)?;
            scope = access.with_common(&common);
            body = query.node.without_with_clause();
            (&scope, crate::QuerySource { node: &body, ..query })
        } else {
            (access, query)
        };
        let resolver = access.resolver()?;
        let mut analyzed = crate::select::analyze_select(resolver, b"", query,
            crate::select::SelectPurpose::Execute(Parameters::Prepared(&params)), || Ok(access))?;
        let discard = result.oid() == Oid::VOID;
        let mut modifiers = Vec::new();
        if result.is_composite() {
            let fields = resolver.composite_fields(result.oid())?;
            if fields.len() != analyzed.query.projection.len() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("return type mismatch in function declared to return {}", resolver.format_type(result.oid(), None)?)).into());
            }
            let lookup = Binder::simple(resolver);
            for (slot, (column, (_, ty))) in analyzed.query.projection.iter_mut().zip(fields).enumerate() {
                if ty.numeric_spec().is_some() { modifiers.push((slot, ty.clone())); }
                column.expression = binding::assignment_expression(&lookup, column.expression.clone(), ty.clone())?;
                column.sql_type = Some(column.expression.try_return_type().unwrap_or(&ty).clone());
            }
        } else if !discard {
            let [column] = analyzed.query.projection.as_mut_slice() else {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "return type mismatch in function declared to return a scalar").into());
            };
            let lookup = Binder::simple(resolver);
            column.expression = binding::assignment_expression(&lookup, column.expression.clone(), result.clone())?;
            // Same-OID assignments can forward a stored column unchanged. The
            // inner projection must retain its layout, including LOB metadata.
            column.sql_type = Some(column.expression.try_return_type().unwrap_or(result).clone());
        }
        let plan = analyzed.plan(resolver)?;
        let Some((parameters, control)) = execution else { return Ok(None) };
        // Assignment binding leaves numeric scale enforcement to the
        // destination. SQL function rows never pass through a table writer.
        // Apply the declared scale after any set operation has finished.
        let mut assignments = Vec::new();
        for (slot, ty) in modifiers {
            let input = scalar::PhysicalExpr::input(scalar::InputSlot(slot), plan.columns()[slot].descriptor.sql_type.clone());
            let kind = scalar::PhysicalExprKind::assignment(input, &ty, scalar::OverflowPolicy::Error)
                .ok_or_else(sql_error::unsupported)?;
            assignments.push((slot, scalar::PhysicalExpr::try_new(kind, ty)?));
        }
        let mut functions = crate::session::functions::Calls::new(self, access);
        if let Some(checks) = checks { functions = functions.with_checks(checks); }
        let mut value = values::ScalarValue::NULL;
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                if let Some(rows) = rows.as_deref_mut() {
                    while let Some(mut batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                        for row in &mut batch {
                            for (slot, assignment) in &assignments {
                                row[*slot] = assignment.evaluate_with_values(row, &[], eval)?;
                            }
                        }
                        rows.extend(batch);
                    }
                } else if discard {
                    // Even unused outputs can have effects on each input row.
                    while batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())?.is_some() {}
                } else if let Some(rows) = batches.next_batch(std::num::NonZeroUsize::MIN)? {
                    value = rows.into_iter().next().and_then(|mut row| row.pop()).ok_or_else(sql_error::invalid_row)?;
                }
                Ok(())
            })
        })?;
        // The first row (or NULL for no rows) crosses the result domain
        // once. A table-function scan expands it only after this check.
        if result.is_domain() {
            functions.invoke(
                sql_types::postgres::routines::SessionFunction::DomainInput(result.oid(), None),
                std::slice::from_ref(&value),
            )?;
        }
        Ok(Some(value))
    }

    pub(super) fn function_ddl(
        &self,
        ddl: &Ddl<'_>,
        resolver: Resolver<'_, '_>,
        syntax: parser::FunctionSyntax<'_>,
        behavior: DropBehavior,
        notices: &mut Notices,
        installation: Option<&super::extension::Installation<'_>>,
    ) -> error::Result<&'static str> {
        let name = table_name(crate::TableReference {
            schema: installation.map(|i| i.schema.as_bytes()).or_else(|| syntax.name.schema.map(parser::Node::as_text)),
            name: syntax.name.table.as_text(),
        })?;
        let drop_tag = match syntax.target {
            RoutineTarget::Function => "DROP FUNCTION",
            RoutineTarget::Procedure => "DROP PROCEDURE",
            RoutineTarget::Aggregate => "DROP AGGREGATE",
            RoutineTarget::Routine => "DROP ROUTINE",
        };
        if syntax.if_exists && !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
            super::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
            return Ok(drop_tag);
        }
        let config = match &syntax.body {
            Some(body) => {
                let config = self.function_settings(body.settings)?;
                if !config.is_empty() && (body.standard || body.internal || body.language_c
                    || syntax.target != RoutineTarget::Function)
                {
                    return Err(sql_error::unsupported());
                }
                config
            }
            None => Vec::new(),
        };
        // A C input function may introduce its own shell return type.
        // Its byte layout and permitted host signature are checked together
        // when CREATE TYPE completes the shell.
        if let (Some(body), [(_, arg)]) = (syntax.body.as_ref(), syntax.args.as_slice()) {
            if body.language_c && body.strict && !body.returns_set && !body.replace
                && matches!(body.volatility, parser::FunctionVolatility::Immutable)
            {
                let input = parser::expression::declared_type_name(arg);
                let output = parser::expression::declared_type_name(body.result);
                let is_cstring = |name: Option<(Option<&str>, &str)>|
                    matches!(name, Some((None | Some("pg_catalog"), "cstring")));
                if is_cstring(input) || is_cstring(output) {
                    let incoming = is_cstring(input);
                    let target = if incoming { body.result } else { *arg };
                    let (schema, label) = parser::expression::declared_type_name(target)
                        .ok_or_else(sql_error::unsupported)?;
                    if target.collection_children().is_some()
                        || parser::expression::type_syntax(target).argument_count != 0 {
                        return Err(sql_error::unsupported());
                    }
                    let custom = match resolver.type_oid(schema, label)? {
                        Some(id) => {
                            if resolver.type_definition(id)?.is_some_and(|row| row.typisdefined == 0) {
                                let kind = if incoming { "return" } else { "argument" };
                                let mut notice = super::super::Notice::new("NOTICE", SqlState::SUCCESSFUL_COMPLETION,
                                    format!("{kind} type {label} is only a shell"));
                                if !incoming { notice.position = Some(arg.span().start + 1); }
                                notices.0.push(notice);
                            }
                            id
                        }
                        None if incoming => {
                            let dest = resolver.creation_target(catalog::TableName {
                                schema: schema.unwrap_or(""), table: label,
                            })?;
                            let id = ddl.create_shell(dest)?;
                            let mut notice = super::super::Notice::new("NOTICE", SqlState::SUCCESSFUL_COMPLETION,
                                format!(r#"type "{label}" is not yet defined"#));
                            notice.detail = Some("Creating a shell type definition.".into());
                            notices.0.push(notice);
                            id
                        }
                        None => return Err(sql_error::unsupported()),
                    };
                    let (arg, result) = if incoming { (Oid::CSTRING, custom) } else { (custom, Oid::CSTRING) };
                    let symbol = std::str::from_utf8(body.symbol.unwrap_or(syntax.name.table.as_text()))?;
                    ddl.create_io_function(resolver.creation_target(name)?, arg, result, symbol,
                        Some(std::str::from_utf8(body.source)?))?;
                    return Ok("CREATE FUNCTION");
                }
            }
        }
        if let Some(body) = syntax.body.as_ref().filter(|body| body.internal && body.strict && !body.returns_set
            && !body.replace && matches!(body.volatility, parser::FunctionVolatility::Immutable)
            && matches!(body.source,b"textin" | b"textout" | b"int4in" | b"int4out" | b"int8in" | b"int8out")) {
            let [(_,arg)] = syntax.args.as_slice() else { return Err(sql_error::unsupported()) };
            let input = crate::ddl::declared_type_oid(resolver,arg)?.ok_or_else(sql_error::unsupported)?;
            let result = crate::ddl::declared_type_oid(resolver,body.result)?.ok_or_else(sql_error::unsupported)?;
            ddl.create_io_function(resolver.creation_target(name)?,input,result,std::str::from_utf8(body.source)?,None)?;
            for (id, kind, position) in [(input, "argument", Some(arg.span().start + 1)), (result,"return", None)] {
                if let Some(row) = resolver.type_definition(id)?.filter(|row| row.typisdefined == 0) {
                    let mut notice = super::super::Notice::new("NOTICE",SqlState::SUCCESSFUL_COMPLETION,
                        format!("{kind} type {} is only a shell",row.typname));
                    notice.position = position;
                    notices.0.push(notice);
                }
            }
            return Ok("CREATE FUNCTION");
        }
        let mut args = Vec::with_capacity(syntax.args.len());
        let mut output_types = Vec::new();
        let allow_polymorphic = syntax.body.as_ref().is_none_or(|body| body.plpgsql);
        for (node, input, output) in syntax.parameter_types() {
            // An internal function can name a shell before CREATE TYPE
            // supplies its storage. Only a known implementation can supply
            // the missing physical representation during body analysis.
            if syntax.args.len() == 1 && syntax.body.as_ref().is_some_and(|body|
                body.internal && body.source == b"hashint4" && !body.returns_set)
            {
                if let Some(id) = crate::ddl::declared_type_oid(resolver, node)? {
                    if let Some(row) = resolver.type_definition(id)?.filter(|r| r.is_base_definition() && r.typisdefined == 0) {
                        let mut notice = super::super::Notice::new("NOTICE", SqlState::SUCCESSFUL_COMPLETION,
                            format!("argument type {} is only a shell", row.typname));
                        notice.position = Some(node.span().start + 1);
                        notices.0.push(notice);
                        args.push(sql_types::SqlType::domain(id, Oid::INT4.sql_type()).ok_or_else(sql_error::unsupported)?);
                        continue;
                    }
                }
            }
            if syntax.if_exists && !super::type_drop::signature_exists(resolver, node, notices)? {
                return Ok(drop_tag);
            }
            let ty = if syntax.target == RoutineTarget::Aggregate && syntax.body.is_none() {
                crate::ddl::identity_type(resolver, node)?
            } else if let Some(ty) = referenced_column_type(resolver, node, true, notices)? {
                ty
            } else {
                argument_type(resolver, node, allow_polymorphic)?
            };
            if output {
                output_types.push(ty.builtin().ok_or_else(sql_error::unsupported)?);
            }
            if input {
                args.push(ty);
            }
        }
        let Some(body) = syntax.body else {
            let Some(oid) = resolve_routine(
                resolver, name, &args, syntax.omitted_signature, syntax.if_exists, notices, syntax.target, &syntax.args,
            )? else { return Ok(drop_tag) };
            if let Some(alter) = syntax.alter {
                use catalog::FunctionChange;
                use parser::FunctionAlter;
                match alter {
                    FunctionAlter::Setting(action) => {
                        let change = if action.kind() == parser::NodeKind::ResetParameter
                            && action.as_text().eq_ignore_ascii_case(b"all")
                        {
                            FunctionChange::ResetSettings
                        } else {
                            let key = Self::session_key(action.as_text())?;
                            let mut options = self.function_settings(std::slice::from_ref(action))?;
                            let value = options.pop().map(|(_, value)| value);
                            FunctionChange::Setting { name: key.name(), value }
                        };
                        ddl.alter_function(oid, change)?;
                    }
                    FunctionAlter::SetSchema(schema) =>
                        ddl.transfer(catalog::SchemaObject::Procedure(oid), std::str::from_utf8(schema)?)?,
                    FunctionAlter::Volatility(value) =>
                        ddl.alter_function(oid, FunctionChange::Volatility(function_volatility(&value)))?,
                    FunctionAlter::Strict(strict) => ddl.alter_function(oid, FunctionChange::Strict(strict))?,
                    FunctionAlter::Owner(name) => ddl.alter_function(oid, FunctionChange::Owner(std::str::from_utf8(name)?))?,
                    FunctionAlter::Security(definer) => ddl.alter_function(oid, FunctionChange::Security(definer))?,
                }
                return Ok("ALTER FUNCTION");
            }
            let label = format!("function {}", resolver.object_name(catalog::Oid::REGPROCEDURE, oid)?);
            let objects = resolver.function_dependents(oid)?;
            super::report_drop(
                ddl.drop_function(oid, behavior),
                behavior,
                label,
                objects,
                notices,
            )?;
            return Ok(drop_tag);
        };
        let name = resolver.creation_target(name)?;
        if body.leakproof && !self.execution_settings().superuser() {
            return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                "only superuser can define a leakproof function").into());
        }
        let cost = match body.cost {
            Some(text) => std::str::from_utf8(text)?.parse::<f32>().ok()
                .filter(|cost| cost.is_finite() && *cost > 0.0)
                .ok_or_else(|| Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "COST must be positive"))?,
            None if body.internal || body.language_c => 1.0,
            None => 100.0,
        };
        let procedure = syntax.target == RoutineTarget::Procedure;
        let declared = if procedure { Some(Oid::VOID) } else { crate::ddl::declared_type_oid(resolver, body.result)? };
        let handler = body.language.filter(|_| body.plpgsql)
            .map(|language| self.instance.languages.resolve(resolver, language)).transpose()?;
        let mut outputs = Vec::new();
        let mut bindings = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for ((&(name, _), &(position, inout)), ty) in body.outputs.iter()
            .zip(&body.output_bindings).zip(output_types)
        {
            bindings.push(query::PlOutput { position, inout });
            if !name.is_empty() && (!used.insert(name) || (!inout && syntax.args.iter().any(|(arg, _)| *arg == Some(name)))) {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{}\" used more than once", std::str::from_utf8(name)?)).into());
            }
            outputs.push((std::str::from_utf8(name)?.to_string(), ty));
        }
        if body.window && (!body.internal || procedure || body.returns_set || !outputs.is_empty()) {
            return Err(sql_error::unsupported());
        }
        let variadic = if let Some(index) = body.variadic {
            if index+1 != args.len() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "VARIADIC parameter must be the last input parameter").into());
            }
            args[index].oid().variadic_element().ok_or_else(|| Diagnostic::error(
                SqlState::INVALID_FUNCTION_DEFINITION,"VARIADIC parameter must be an array"))?
        } else { Oid::INVALID };
        let array_signature = args.iter().any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY));
        let polymorphic_sql = (array_signature || args.iter().any(|ty| matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE)))
            && !body.language_c && !body.internal && !body.plpgsql && !body.standard;
        let polymorphic_block = handler.is_some() && args.iter().any(|ty| ty.oid().pseudo());
        if array_signature && !polymorphic_sql && !polymorphic_block {
            return Err(sql_error::unsupported());
        }
        // An omitted RETURNS clause points at the sole OUT parameter.
        // Its type has already been resolved (and any %TYPE notice emitted).
        let implicit_output = matches!(body.outputs.as_slice(), [(_, node)] if node.span().start == body.result.span().start);
        let reference = if implicit_output {
            None
        } else {
            referenced_column_type(resolver, body.result, false, notices)?
        };
        let result = match declared {
            _ if !procedure && handler.is_some() && (implicit_output || body.result.kind() == parser::NodeKind::Missing) => {
                match outputs.as_slice() {
                    [(_, ty)] => ty.sql_type(),
                    _ => Oid::RECORD.sql_type(),
                }
            }
            Some(Oid::RECORD) if handler.is_some() && outputs.len() != 1 => Oid::RECORD.sql_type(),
            _ if (handler.is_some() && outputs.len() == 1) || reference.is_some() => {
                let ty = match reference {
                    Some(ty) => ty,
                    None => argument_type(resolver, body.result, true)?,
                };
                let required = match outputs.as_slice() {
                    [] => ty.oid(),
                    [(_, oid)] => *oid,
                    _ => Oid::RECORD,
                };
                if ty.oid() != required {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        format!("function result type must be {} because of OUT parameters", resolver.format_type(required, None)?),
                    ).into());
                }
                ty
            }
            Some(oid) if handler.is_some() && outputs.is_empty() && oid.family().is_some() => oid.sql_type(),
            Some(oid @ (Oid::ANYELEMENT | Oid::ANYARRAY | Oid::ANYCOMPATIBLE | Oid::ANYCOMPATIBLEARRAY)) if (polymorphic_sql || polymorphic_block) && outputs.is_empty() => oid.sql_type(),
            Some(Oid::ANYELEMENT) if (body.language_c || body.window) && outputs.is_empty() => {
                if !args.iter().any(|ty| ty.oid() == Oid::ANYELEMENT) {
                    return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                        "cannot determine result data type").into());
                }
                Oid::ANYELEMENT.sql_type()
            }
            Some(Oid::VOID) if !body.language_c && !body.internal && !body.returns_set && outputs.is_empty() => Oid::VOID.sql_type(),
            Some(Oid::RECORD) if !body.language_c && !body.internal && outputs.len() >= 2 => Oid::RECORD.sql_type(),
            _ if !outputs.is_empty() => return Err(sql_error::unsupported()),
            _ => {
                let mut output = binding::ddl::bind_column_type(1, b"result", body.result, true, true)
                    .map_err(crate::ddl::column_error)?;
                crate::ddl::resolve_column_type(resolver, body.result, &mut output)?;
                let result = output.sql_type.ok_or_else(sql_error::unsupported)?;
                if result.builtin().is_some_and(|t| t.pseudo())
                    || (result.is_domain() && (body.returns_set || body.language_c || body.internal || body.standard
                        || (result.base_type().builtin().is_none() && (body.plpgsql || !result.base_type().is_composite()))))
                {
                    return Err(sql_error::unsupported());
                }
                result
            }
        };
        for ty in args.iter().chain([&result]) {
            if ty.is_domain() {
                resolver.require_type_usage(ty.oid())?;
            }
        }
        if handler.is_some() {
            for oid in std::iter::once(result.oid()).chain(outputs.iter().map(|(_, ty)| *ty)) {
                if let Some(required) = oid.missing_polymorphic_input(&args) {
                    let mut error = Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                        "cannot determine result data type");
                    error.detail = Some(format!(
                        "A result of type {} requires at least one input of type {required}.", oid.name()));
                    return Err(error.into());
                }
            }
        }
        // Parameter defaults are analyzed without the routine's argument
        // namespace. Only the body can refer to other input parameters.
        let mut defaults = Vec::new();
        for (node, ty) in body.defaults.iter().zip(&args) {
            if let Some(node) = node {
                let scope = catalog_types::Table {
                    id: Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    columns: Vec::new(),
                };
                defaults.push(self.bind_row_expression(
                    name, resolver, scope, node, ddl::ExpressionUse::Assignment(ty.clone()),
                )?);
            } else if !defaults.is_empty() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "input parameters after one with a default value must also have defaults").into());
            }
        }
        let mut columns = Vec::new();
        let mut names = Vec::new();
        let mut aliases = Vec::new();
        for (i, ((arg, _), ty)) in syntax.args.iter().zip(&args).enumerate() {
            let arg =
                std::str::from_utf8(arg.unwrap_or_default()).map_err(|_| sql_error::syntax())?;
            if !arg.is_empty() && names.iter().any(|n| n == arg) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{arg}\" used more than once"),
                )
                .into());
            }
            names.push(arg.to_string());
            let alias = if arg.is_empty() {
                format!("${}", i + 1)
            } else {
                arg.to_string()
            };
            columns.push(catalog_types::Column {
                id: i as u64 + 1,
                name: alias.as_bytes().to_vec(),
                width:catalog_types::ColumnWidth::Default,
                visibility: catalog_types::ColumnVisibility::Visible,
                not_null_for_read: false,
                generated: false,
                auto_increment: false,
                column_type:binding::column_type(ty.clone(), true)?,
            });
            aliases.push(alias);
        }
        let scope = catalog_types::Table {
            id: catalog::Oid::INVALID,
            schema: name.schema.as_bytes().to_vec(),
            version: std::num::NonZeroU64::MIN,
            columns,
        };
        let messages = notices;
        let stack = super::language::stack_bounds;
        let volatility = match body.volatility {
            parser::FunctionVolatility::Immutable => Volatility::Immutable,
            parser::FunctionVolatility::Stable => Volatility::Stable,
            parser::FunctionVolatility::Volatile => Volatility::Volatile,
        };
        let mut offered = None;
        if let Some(handler) = handler {
            handler.validate(sql_spi::Validation::Function {
                types: &super::language::Schema(resolver),
                definition: sql_spi::Definition {
                    name: name.table, source: body.source, names: &names, args: &args, result: &result,
                    returns_set: body.returns_set, outputs: &outputs, bindings: &bindings,
                },
                span: body.source_span,
                setting: &|name| super::language::setting(&self.settings, name),
                notice: &mut |notice| self.notices.borrow_mut().push(notice.into()),
                projection: &mut offered,
            })?;
        }
        // Index keys and stored constraints run without session services.
        let projection = |source: &[u8], target: &SqlType| -> error::Result<Option<query::Expr>> {
            let mut parsed = parser::parse(
                source, crate::statement::postgres_mode(self.compile_settings()),
                parser::ParseMode::Sql, stack(),
            ).map_err(|_| sql_error::syntax())?;
            let Some(expr) = parsed.sql_function_body(&aliases) else { return Ok(None) };
            // PL checks the returned row against the result descriptor at call
            // time. An assignment cast would silently convert mismatched fields.
            if target.is_composite() {
                let binder = binding::state::Binder::simple(resolver);
                let context = self.compile_settings().binding(name.schema.as_bytes(), false);
                let value = binding::bind_table_expression(
                    expr, scope.clone(), name.table.as_bytes(), context, &binder,
                )?;
                if let Some(ty) = value.sql_type() {
                    if let Some(fields) = ty.record_fields() {
                        let expected = resolver.composite_fields(target.oid())?;
                        if fields.iter().map(|(_, ty)| ty.oid()).ne(expected.iter().map(|(_, ty)| ty.oid())) {
                            return Ok(None);
                        }
                    }
                }
                return binding::assignment_expression(&binder, value, target.clone()).map(Some);
            }
            self.bind_row_expression(name, resolver, scope.clone(), expr,
                ddl::ExpressionUse::Assignment(target.clone())).map(Some)
        };
        let mut notices = Vec::new();
        let mut assertions = Vec::new();
        let mut native = None;
        let mut source = body.source;
        let wasm = !body.plpgsql && body.language == Some(b"wasm");
        let scalar = if wasm {
            self.require_extension_admin()?;
            if body.window || body.security_definer || !config.is_empty() || !body.strict
                || body.returns_set || !defaults.is_empty() || procedure || !outputs.is_empty() {
                return Err(sql_error::unsupported());
            }
            let module = match body.source {
                b"MODULE_PATHNAME" => installation.and_then(|i| i.module).ok_or_else(sql_error::unsupported)?,
                path => std::str::from_utf8(path)?,
            };
            source = body.symbol.ok_or_else(sql_error::unsupported)?;
            native = Some(self.bind_wasm(module, std::str::from_utf8(source)?, &args, result.oid())?);
            None
        } else if body.window {
            if !self.execution_settings().superuser() {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    "permission denied for language internal").into());
            }
            use sql_types::postgres::builtins::procedure as proc;
            let oid = match body.source {
                b"window_nth_value" => proc::NTH_VALUE,
                b"window_first_value" => proc::FIRST_VALUE,
                b"window_last_value" => proc::LAST_VALUE,
                b"window_row_number" => proc::ROW_NUMBER,
                b"window_rank" => proc::RANK,
                b"window_dense_rank" => proc::DENSE_RANK,
                b"window_percent_rank" => proc::PERCENT_RANK,
                b"window_cume_dist" => proc::CUME_DIST,
                b"window_ntile" => proc::NTILE,
                b"window_lag" => proc::LAG,
                b"window_lag_with_offset" => proc::LAG_OFFSET,
                b"window_lead" => proc::LEAD,
                b"window_lead_with_offset" => proc::LEAD_OFFSET,
                _ => return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                    format!(r#"there is no built-in function named "{}""#,std::str::from_utf8(body.source)?)).into()),
            };
            let kernel = sql_types::postgres::routines::routine(oid).ok_or_else(sql_error::unsupported)?;
            if kernel.result != result.oid() || !args.iter().map(|t|t.oid()).eq(kernel.args.iter().copied()) {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "window function signature does not match internal implementation").into());
            }
            native = Some(query::FunctionBody::Window { implementation:oid,names:names.clone() });
            None
        } else if body.language_c {
            if !self.execution_settings().superuser() {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    "permission denied for language c").into());
            }
            // The built-in path operator is statically linked. Other C routines
            // must pass validation by the configured PostgreSQL host.
            let module = std::path::Path::new(std::str::from_utf8(body.source)?)
                .file_name().and_then(|s| s.to_str());
            let inputs = args.iter().map(|t| t.oid()).collect::<Vec<_>>();
            match (module, syntax.name.table.as_text(), inputs.as_slice(), result.oid()) {
                (Some("regress.so" | "regress.dylib"), b"interpt_pp", [Oid::PATH, Oid::PATH], Oid::POINT)
                    if body.symbol.is_none() && body.strict && !body.returns_set =>
                    Some(b"SELECT pg_catalog.path_intersection_point($1, $2)".to_vec()),
                _ if !body.returns_set => {
                    source = body.symbol.unwrap_or(syntax.name.table.as_text());
                    let library = std::str::from_utf8(body.source)?;
                    self.validate_native_scalar(ddl.storage().transaction(), library,
                        std::str::from_utf8(source)?, &args, &result, body.strict)?;
                    native = Some(query::FunctionBody::Native {
                        result: result.oid(), library: library.to_owned(),
                    });
                    None
                }
                _ => return Err(sql_error::unsupported()),
            }
        } else if body.internal {
            if !self.execution_settings().superuser() {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    "permission denied for language internal").into());
            }
            // Only map known signatures to typed expressions. An internal
            // symbol is never interpolated into SQL or dynamically loaded.
            let inputs = args.iter().map(|ty| ty.oid()).collect::<Vec<_>>();
            let expression = match (body.source, inputs.as_slice(), result.oid()) {
                (b"lower", [_], Oid::TEXT) if args[0].base_type().oid() == Oid::TEXT => "SELECT lower($1)",
                (b"hashint4", [_], Oid::INT4) if args[0].base_type().oid() == Oid::INT4 =>
                    "SELECT pg_catalog.hashint4($1)",
                (b"int4eq", [Oid::INT4, Oid::INT4], Oid::BOOL) => "SELECT $1 = $2",
                (b"int4lt", [Oid::INT4, Oid::INT4], Oid::BOOL) => "SELECT $1 < $2",
                (name, [a,b], Oid::BOOL) if a == b && a == &Oid::INT4_ARRAY => match name {
                    b"array_lt" => "SELECT $1 < $2",
                    b"array_le" => "SELECT $1 <= $2",
                    b"array_eq" => "SELECT $1 = $2",
                    b"array_ge" => "SELECT $1 >= $2",
                    b"array_gt" => "SELECT $1 > $2",
                    _ => return Err(sql_error::unsupported()),
                },
                (b"btarraycmp", [Oid::INT4_ARRAY, Oid::INT4_ARRAY], Oid::INT4) =>
                    "SELECT CASE WHEN $1 < $2 THEN -1 WHEN $1 = $2 THEN 0 ELSE 1 END",
                _ => return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                    format!(r#"there is no built-in function named "{}""#, std::str::from_utf8(body.source)?)).into()),
            };
            Some(expression.as_bytes().to_vec())
        } else {
            None
        };
        let row_query = !body.language_c && !body.plpgsql && !body.internal && !body.standard
            && body.returns_set && (result.is_composite() || result.builtin().is_some());
        let query_body = !wasm && !procedure && !body.language_c && !body.plpgsql && !body.returns_set
            && (result.builtin().is_some() || result.is_domain())
            && parser::parse(body.source, crate::statement::postgres_mode(self.compile_settings()),
                parser::ParseMode::Sql, parser::StackBounds { low: 0, high: usize::MAX }).ok().is_some_and(|p| {
                    (result.oid() == Oid::VOID && (p.root().kind() == parser::NodeKind::CreateTable
                        || (body.atomic && p.root().kind() == parser::NodeKind::Update)))
                        || p.root().as_query().is_some_and(|query| result.oid() == Oid::VOID || result.is_domain() || !query.sources().is_empty() || query.limit().is_some()
                        || query.projections().any(|item| item.node().contains_subquery()))
                });
        let script = (!wasm && !body.language_c && !body.plpgsql && !body.internal && !body.standard && !procedure)
            .then(|| parser::routine_commands(body.source, stack())).flatten()
            .filter(|commands| body.security_definer || !config.is_empty() || commands.len() > 1
                || (result.oid() == Oid::VOID && !query_body));
        if body.security_definer || !config.is_empty() {
            // Expressions run without a session. Keep the routine boundary for identity changes.
            offered = None;
        }
        let value = if let Some(commands) = script {
            if body.returns_set || !outputs.is_empty() || volatility != Volatility::Volatile {
                return Err(sql_error::unsupported());
            }
            self.validate_sql_body(&commands, result.oid())?;
            query::FunctionBody::SqlQuery { result: result.oid(), outputs: Vec::new(), updates: Vec::new(), select: None }
        } else if let Some(sql_spi::Projection::Row(columns)) = offered {
            let fields = resolver.composite_fields(result.oid())?;
            if body.returns_set || fields.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            let mut values = Vec::with_capacity(fields.len());
            for (sql, (_, ty)) in columns.into_iter().zip(fields) {
                values.push(match sql {
                    Some(sql) => projection(&sql, &ty)?.ok_or_else(sql_error::unsupported)?,
                    None => query::Expr::Null,
                });
            }
            query::FunctionBody::Expression(Box::new(query::Expr::Call {
                function: query::Function::Record,
                return_type: result.clone(),
                operands: values.into(),
                nullable: false,
                sql: None,
            }))
        } else if handler.is_some() {
            let mut stored = None;
            if let Some(sql_spi::Projection::Scalar {
                sql, assertions: checks, notices: messages,
            }) = offered.filter(|_| {
                !procedure && outputs.is_empty() && !body.returns_set && !polymorphic_block
                    && !result.is_domain() && result.oid() != Oid::RECORD
                    && (!result.is_composite() || volatility == Volatility::Immutable)
            }) {
                let bind = || -> error::Result<Option<_>> {
                    let Some(expr) = projection(&sql, &result)? else { return Ok(None) };
                    if calls_user_function(&expr) { return Ok(None); }
                    let mut bound = Vec::with_capacity(checks.len());
                    for check in checks {
                        let Some(condition) = projection(&check.condition, &Oid::BOOL.sql_type())? else {
                            return Ok(None);
                        };
                        let message = if let Some(sql) = check.message {
                            let Some(value) = projection(&sql, &Oid::TEXT.sql_type())? else {
                                return Ok(None);
                            };
                            Some(value)
                        } else { None };
                        if calls_user_function(&condition) || message.as_ref().is_some_and(calls_user_function) {
                            return Ok(None);
                        }
                        bound.push(query::FunctionAssertion { condition, message });
                    }
                    Ok(Some((expr, bound)))
                };
                match bind() {
                    Ok(Some((expr, bound))) => {
                        assertions = bound;
                        notices = messages;
                        stored = Some(query::FunctionBody::Expression(Box::new(expr)));
                    }
                    Ok(_) => (),
                    Err(error) if deferred_binding(&error) => (),
                    Err(error) => return Err(error),
                }
            }
            match stored {
                Some(body) => body,
                None if result.record_element().is_some() => return Err(sql_error::unsupported()),
                None => query::FunctionBody::Block { result: result.oid(), outputs, bindings },
            }
        } else if let Some(native) = native { native } else if polymorphic_sql {
            // A polymorphic SQL body can only be analyzed once the call
            // supplies concrete parameter types. Check the statement syntax now.
            let parsed = crate::session::parse(body.source, self.compile_settings())?;
            if !matches!(parsed.classify()?, crate::Statement::Select { explain: None, .. }) {
                return Err(sql_error::unsupported());
            }
            query::FunctionBody::SqlQuery { result: result.oid(), outputs: Vec::new(), updates: Vec::new(), select: None }
        } else if query_body || row_query || (!body.plpgsql && !outputs.is_empty()) {
            let tx = ddl.storage().transaction();
            let access = crate::session::Access {
                memory: &self.memory,
                statement: None,
                path: self.search_path(),
                prepared: Some(&self.statements),
                cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
                commands: Some(&self.commands),
                settings: Some((self.config.as_ref(), self.execution_settings())),
                statement_settings: None,
                bindings: Default::default(),
                common: &[], transition_tables: &[],
                owner: Some(tx),
                reads: None,
                instance: &self.instance,
                snapshot: self.instance.engine().catalog_snapshot(tx)?,
            };
            let mut updates = Vec::new();
            let mut select = None;
            if !outputs.is_empty() {
                self.record_query(&access, body.source, &names, &args, &outputs, volatility, None)?;
                if body.atomic {
                    let (parsed, slots) = self.routine_statement(body.source, &names, &args)?;
                    let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
                        return Err(sql_error::unsupported());
                    };
                    let types = slots.iter().map(|&slot| Some(args[slot].clone())).collect::<Vec<_>>();
                    select = Some(atomic::bind_select(&access, name, query, &types, slots, &args, messages)?);
                }
            } else if result.oid() == Oid::VOID {
                let parsed = crate::session::parse(body.source, self.compile_settings())?;
                match parsed.classify()? {
                    crate::Statement::Write(write) if body.atomic && args.is_empty() => {
                        updates = atomic::bind(&access, name, write, messages).map_err(|err| {
                            match err.downcast::<sql_error::LocatedDiagnostic>() {
                                Ok(mut located) => {
                                    located.offset += body.source_offset;
                                    located.into()
                                }
                                Err(err) => err,
                            }
                        })?;
                    }
                    crate::Statement::Ddl(crate::DdlStatement::CreateAs { query, .. }) => {
                        // Validate without creating the target or running the source.
                        crate::session::plan_read(&access, query, binding::state::Parameters::Simple,
                            crate::select::ScanParameters::Describe)?;
                    }
                    crate::Statement::Select { .. } => {
                        self.function_query(&access, body.source, name.table, &names, &args, &result, None, None, None)?;
                    }
                    _ => return Err(sql_error::unsupported()),
                }
            } else {
                self.function_query(&access, body.source, name.table, &names, &args, &result, None, None, None)?;
            }
            query::FunctionBody::SqlQuery { result: result.oid(), outputs, updates, select }
        } else {
            let expr = {
                let mut parsed = parser::parse(
                    scalar.as_deref().unwrap_or(body.source),
                    crate::statement::postgres_mode(self.compile_settings()),
                    parser::ParseMode::Sql,
                    parser::StackBounds {
                        low: 0,
                        high: usize::MAX,
                    },
                )
                .map_err(|_| sql_error::syntax())?;
                if procedure && parsed.root().kind() == parser::NodeKind::EmptyQuery {
                    // An empty SQL procedure still resolves privileges and evaluates
                    // CALL arguments. Its discarded expression has no side effects.
                    query::Expr::Null
                } else {
                    let mut fields = parsed.sql_function_projection(&aliases).ok_or_else(sql_error::unsupported)?;
                    if fields.len() > 1 && result.is_composite() && !body.returns_set && !body.plpgsql {
                        let attributes = resolver.composite_fields(result.oid())?;
                        if attributes.len() != fields.len() {
                            return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                                "return type mismatch in function declared to return a composite type").into());
                        }
                        let values = fields.zip(attributes).map(|(field, (_, ty))| {
                            self.bind_row_expression(name, resolver, scope.clone(), field,
                                ddl::ExpressionUse::Assignment(ty))
                        }).collect::<error::Result<Vec<_>>>()?;
                        query::Expr::Call {
                            function: query::Function::Record, return_type: result.clone(),
                            operands: values.into(), nullable: false, sql: None,
                        }
                    } else if fields.len() != 1 {
                        return Err(sql_error::unsupported());
                    } else if procedure {
                        let expr = fields.next().ok_or_else(sql_error::unsupported)?;
                        // CALL evaluates its projection but discards the result.
                        let binder = binding::state::Binder::simple(resolver);
                        let context = self.compile_settings().binding(name.schema.as_bytes(), false);
                        binding::bind_table_expression(expr, scope, name.table.as_bytes(), context, &binder)?
                    } else {
                        let expr = fields.next().ok_or_else(sql_error::unsupported)?;
                        self.bind_row_expression(
                            name, resolver, scope, expr, ddl::ExpressionUse::Assignment(result.clone()),
                        )?
                    }
                }
            };
            let expr = if expr.sql_type().is_some_and(|ty| ty.is_domain() && ty.base_type() == &result) {
                query::Expr::Call {
                    function: query::Function::Cast, return_type: result.clone(),
                    operands: Box::new([expr]), nullable: true, sql: None,
                }
            } else { expr };
            // Stored scalar expressions have a closed builtin call graph.
            // SQL bodies invoking another user routine must rebind its name
            // at invocation, just like a SELECT with a FROM clause.
            fn invokes_routine(expr: &query::Expr) -> bool {
                matches!(expr, query::Expr::Call { sql: Some(_), .. }) || expr.any_child(invokes_routine)
            }
            if !body.plpgsql && !body.standard && !body.returns_set && result.builtin().is_some()
                && invokes_routine(&expr)
            {
                query::FunctionBody::SqlQuery { result: result.oid(), outputs: Vec::new(), updates: Vec::new(), select: None }
            } else {
                query::FunctionBody::Expression(Box::new(expr))
            }
        };
        if result.is_composite() && resolver.temporary_type_dependency(name.schema, result.oid())? {
            let mut note = super::super::Notice::new("NOTICE", SqlState::SUCCESSFUL_COMPLETION,
                format!(r#"function "{}" will be effectively temporary"#, name.table));
            note.detail = Some(format!("It depends on temporary type {}.", resolver.format_type(result.oid(), None)?));
            messages.0.push(note);
        }
        ddl.create_function(
            name,
            FunctionDefinition {
                variadic,
                kind: if procedure { ProcedureKind::Procedure } else if body.window { ProcedureKind::Window }
                    else { ProcedureKind::Function },
                replace: body.replace,
                defaults,
                standard: body.standard,
                atomic: body.atomic,
                language: handler.map_or(sql_types::postgres::routines::RoutineLanguage::Sql, |h| h.language()),
                internal: body.internal,
                security_definer: body.security_definer,
                config: config.into_iter().map(|(key, value)| format!("{}={value}", key.name())).collect(),
                strict: body.strict,
                assertions,
                leakproof: body.leakproof,
                parallel: body.parallel,
                cost,
                notices,
                args,
                names,
                result,
                returns_set: body.returns_set,
                volatility,
                source: std::str::from_utf8(source)
                    .map_err(|_| sql_error::syntax())?
                    .into(),
                body: value,
            },
            installation.map(|i| i.oid),
        )?;
        Ok(if procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" })
    }
}

impl Session {
    pub(super) fn complete_fixed_type(
        &self, ddl: &Ddl<'_>, resolver: Resolver<'_, '_>, name: catalog::TableName<'_>, options: &[parser::Node],
    ) -> error::Result<()> {
        let mut args = std::collections::BTreeMap::new();
        for option in options {
            let (key, value) = option.storage_parameter().ok_or_else(sql_error::syntax)?;
            let key = std::str::from_utf8(key)?;
            if !matches!(key, "input" | "output" | "internallength" | "alignment" | "typmod_in" | "typmod_out") {
                return Err(sql_error::unsupported());
            }
            let value = std::str::from_utf8(value.ok_or_else(sql_error::syntax)?)?;
            if args.insert(key, value).is_some() { return Err(sql_error::syntax()); }
        }
        let required = |key: &str| args.get(key).copied().ok_or_else(sql_error::unsupported);
        let size = required("internallength")?.parse::<i16>().ok().filter(|n| *n > 0)
            .ok_or_else(sql_error::unsupported)?;
        let alignment = match args.get("alignment").copied().unwrap_or("int4") {
            "char" => 'c', "int2" => 's', "int4" => 'i', "double" => 'd',
            _ => return Err(sql_error::unsupported()),
        };
        let modifiers = match (args.get("typmod_in"), args.get("typmod_out")) {
            (None, None) => None,
            (Some(&"numerictypmodin"), Some(&"numerictypmodout")) => Some((Oid(2917), Oid(2918))),
            _ => return Err(sql_error::unsupported()),
        };
        let id = resolver.type_oid(Some(name.schema), name.table)?.ok_or_else(sql_error::unsupported)?;
        let function = |key, arg| -> error::Result<Oid> {
            let proc = resolver.function_oid(None, required(key)?, &[arg])?.ok_or_else(sql_error::unsupported)?;
            let io = resolver.fixed_io(proc, size)?;
            if io.input != (key == "input") { return Err(sql_error::unsupported()); }
            self.type_io(Some(ddl.storage().transaction()), &io, None)?;
            Ok(proc)
        };
        let input = function("input", Oid::CSTRING)?;
        let output = function("output", id)?;
        ddl.complete_base_type(id, input, output, catalog::BaseLayout::Fixed { size, alignment, modifiers })
    }
}

fn calls_user_function(expr: &query::Expr) -> bool {
    matches!(expr, query::Expr::Call { sql: Some(_), .. }) || expr.any_child(calls_user_function)
}

// The optional schema projection can fail to bind before the first call.
// Runtime PL statements always resolve their SQL in the executing snapshot.
fn deferred_binding(error: &error::Error) -> bool {
    Diagnostic::from_error(error).is_some_and(|report| report.state.code().starts_with("22") || matches!(report.state,
        SqlState::UNDEFINED_COLUMN | SqlState::UNDEFINED_FUNCTION | SqlState::UNDEFINED_TABLE
        | SqlState::UNDEFINED_PARAMETER | SqlState::FEATURE_NOT_SUPPORTED
        | SqlState::DATATYPE_MISMATCH | SqlState::CANNOT_COERCE))
}
