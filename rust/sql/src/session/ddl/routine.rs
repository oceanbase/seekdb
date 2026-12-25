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
mod change;
mod record;
mod signature;
use super::{table_name, Ddl, Notices, Session};
use catalog::{FunctionDefinition, Oid, Resolver};
use ddl::DropBehavior;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::{ProcedureKind, Volatility}, SqlType};
use parser::RoutineTarget;

pub(super) use crate::ddl::signature_type;

fn function_cost(text: &[u8]) -> error::Result<f32> {
    std::str::from_utf8(text)?
        .parse::<f32>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| {
            Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "COST must be positive").into()
        })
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
    let Some(oid) = lookup_routine(resolver, name, args, omitted_signature, if_exists, notices, target, nodes)?
        else { return Ok(None) };
    if !target.accepts(resolver.routine_kind(oid)?) {
        let qualified = if name.schema.is_empty() { name.table.to_owned() } else { format!("{}.{}", name.schema, name.table) };
        let types = args.iter().map(|t| resolver.format_type(t.oid(), None)).collect::<Result<Vec<_>, _>>()?.join(", ");
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            format!("{qualified}({types}) is not a {}", target.label())).into());
    }
    Ok(Some(oid))
}

fn lookup_routine(
    resolver: Resolver<'_, '_>, name: catalog::TableName<'_>, args: &[SqlType],
    omitted_signature: bool, if_exists: bool, notices: &mut Notices,
    target: RoutineTarget, nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let kind = target.label();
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
    reference_oid(resolver, reference, RoutineTarget::Function, false, notices)
}

pub(super) fn grant_function(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    kind: RoutineTarget,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    reference_oid(resolver, reference, kind, true, notices)
}

fn reference_oid(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    target: RoutineTarget,
    grant: bool,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    let name = super::opclass::object_name(&reference.name)?;
    let omitted = reference.args.is_none();
    let args = reference.args.unwrap_or_default().into_iter()
        .map(|node| signature_type(resolver, node))
        .collect::<error::Result<Vec<_>>>()?;
    let oid = lookup_routine(resolver, name, &args, omitted, false, notices, target, &[])?
        .ok_or_else(sql_error::unsupported)?;
    check_routine_kind(resolver, oid, target, grant)?;
    Ok(oid)
}

fn body_error(err: error::Error, offset: usize) -> error::Error {
    match err.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(mut located) => {
            located.offset += offset;
            located.into()
        }
        Err(err) => err,
    }
}

impl Session {
    pub(super) fn routine_statement<'sql>(
        &self,
        source: &'sql [u8],
        names: &[String],
        args: &[SqlType],
        resolver: catalog::Resolver<'_, '_>,
        routine: &str,
    ) -> error::Result<(crate::ParsedStatement<'sql>, Vec<usize>)> {
        let mut parsed = crate::session::parse(source, self.compile_settings())?;
        if source.contains(&b'*') && args.iter().any(SqlType::is_composite) {
            let mut records = Vec::new();
            for (name, ty) in names.iter().zip(args) {
                if !name.is_empty() && ty.is_composite() {
                    let fields = resolver
                        .composite_fields(ty.oid())?
                        .into_iter()
                        .map(|(name, _)| name)
                        .collect();
                    records.push((name.clone(), fields));
                }
            }
            parsed.routine_record_arguments(routine, &records);
        }
        let count = parsed.parameter_count().map_err(|_| sql_error::unsupported())? as usize;
        parsed.check_parameters(args.len())?;
        let slots = if names.is_empty() && count != 0 {
            (0..count).collect()
        } else {
            let ordinals = (1..=count).map(|i| format!("${i}")).collect::<Vec<_>>();
            let locals = names
                .iter()
                .chain(&ordinals)
                .map(|name| parser::LocalName::Value(name))
                .collect::<Vec<_>>();
            parsed
                .bind_locals(&locals)?
                .into_iter()
                .map(|i| i.checked_sub(names.len()).unwrap_or(i))
                .collect()
        };
        Ok((parsed, slots))
    }

    /// SQL string bodies are checked at definition time and resolved again
    /// under the caller's snapshot and privileges. Coerce before lowering,
    /// preserving the declared result type even for an empty input.
    pub(super) fn function_query(
        &self,
        access: &crate::session::Access<'_>,
        routine: &str,
        source: &[u8],
        names: &[String],
        args: &[SqlType],
        result: &SqlType,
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
        parsed.check_parameters(args.len())?;
        if source.contains(&b'*') {
            let records = names
                .iter()
                .zip(&layouts)
                .filter(|(_, fields)| !fields.is_empty())
                .map(|(name, fields)| {
                    (
                        name.clone(),
                        fields.iter().map(|(n, _)| n.clone()).collect(),
                    )
                })
                .collect::<Vec<_>>();
            parsed.routine_record_arguments(routine, &records);
        }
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
        let crate::Statement::Select {
            query,
            explain: None,
        } = parsed.classify()?
        else {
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
                        physical_expr::record::expand(value, fields)?.get(slot).cloned().ok_or_else(sql_error::invalid_row)?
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
        let anonymous = result.oid() == Oid::RECORD;
        let whole = result.is_composite() && matches!(analyzed.query.projection.as_slice(),
            [column] if column.expression.sql_type().is_some_and(|ty| ty.oid() == result.oid()));
        let mut row_types = Vec::new();
        if anonymous {
            row_types = analyzed
                .query
                .projection
                .iter()
                .map(|column| {
                    column
                        .sql_type
                        .clone()
                        .or_else(|| column.expression.sql_type())
                        .ok_or_else(sql_error::unsupported)
                })
                .collect::<error::Result<Vec<_>>>()?;
        } else if result.is_composite() && !whole {
            let fields = resolver.composite_fields(result.oid())?;
            if let [target] = analyzed.query.projection.as_slice() {
                if matches!(&target.expression, query::Expr::Call {
                    function: query::Function::WholeRow(..), return_type, ..
                } if return_type.oid()==Oid::RECORD)
                {
                    let mut error = Diagnostic::error(
                        SqlState::CANNOT_COERCE,
                        format!(
                            "cannot cast type record to {}",
                            resolver.format_type(result.oid(), None)?
                        ),
                    );
                    error.hint = Some(
                        "Cast the whole-row variable to the desired type explicitly.".to_owned(),
                    );
                    return Err(error.into());
                }
            }
            row_types.extend(fields.iter().map(|(_, ty)| ty.clone()));
            if fields.len() != analyzed.query.projection.len() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("return type mismatch in function declared to return {}", resolver.format_type(result.oid(), None)?)).into());
            }
            let lookup = Binder::simple(resolver);
            for (slot, (column, (_, ty))) in
                analyzed.query.projection.iter_mut().zip(fields).enumerate()
            {
                let assigned =
                    binding::assignment_expression(&lookup, column.expression.clone(), ty.clone())?;
                if ty.numeric_spec().is_some()
                    || analyzed.query.set.is_some() && ty.oid() == Oid::NUMERIC
                {
                    modifiers.push((slot, ty.clone()));
                    if analyzed.query.set.is_some() {
                        continue;
                    }
                }
                column.expression = assigned;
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
            let input = physical_expr::PhysicalExpr::input(physical_expr::InputSlot(slot), plan.columns()[slot].descriptor.sql_type.clone());
            let kind = physical_expr::PhysicalExprKind::assignment(input, &ty, values::OverflowPolicy::Error)
                .ok_or_else(sql_error::unsupported)?;
            assignments.push((slot, physical_expr::PhysicalExpr::try_new(kind, ty)?));
        }
        let mut functions = crate::session::functions::Calls::new(self, access);
        if let Some(checks) = checks { functions = functions.with_checks(checks); }
        let mut value = values::ScalarValue::NULL;
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                if let Some(rows) = rows.as_deref_mut().filter(|_| !discard) {
                    while let Some(mut batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                        for row in &mut batch {
                            for (slot, assignment) in &assignments {
                                row[*slot] = assignment.evaluate_with_values(row, &[], eval)?;
                            }
                        }
                        if whole {
                            for row in batch {
                                let fields = resolver.composite_fields(result.oid())?.into_iter().map(|(_, ty)| ty).collect();
                                rows.push(physical_expr::record::expand(&row[0], fields)?);
                            }
                        } else {
                            rows.extend(batch);
                        }
                    }
                } else if discard {
                    // Even unused outputs can have effects on each input row.
                    while batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())?.is_some() {}
                } else if let Some(rows) = batches.next_batch(std::num::NonZeroUsize::MIN)? {
                    let mut row = rows.into_iter().next().ok_or_else(sql_error::invalid_row)?;
                    value = if result.is_composite() && !whole || anonymous {
                        for (slot, assignment) in &assignments {
                            row[*slot] = assignment.evaluate_with_values(&row, &[], eval)?;
                        }
                        physical_expr::record::construct(row, &row_types)?
                    } else {
                        row.pop().ok_or_else(sql_error::invalid_row)?
                    };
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
        let drop_tag = change::drop_tag(syntax.target);
        if syntax.if_exists && !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
            super::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
            return Ok(drop_tag);
        }
        let config = match &syntax.body {
            Some(body) => {
                if let Some(message) = body.definition_error {
                    return Err(
                        Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, message).into(),
                    );
                }
                change::validate_attributes(syntax.invalid_attribute)?;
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
                                let mut notice = super::super::Notice::new("NOTICE", SqlState::WRONG_OBJECT_TYPE,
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
                    let mut notice = super::super::Notice::new("NOTICE",SqlState::WRONG_OBJECT_TYPE,
                        format!("{kind} type {} is only a shell",row.typname));
                    notice.position = position;
                    notices.0.push(notice);
                }
            }
            return Ok("CREATE FUNCTION");
        }
        let Some(parameters) = signature::parameters(resolver, &syntax, notices)? else {
            return Ok(drop_tag);
        };
        let Some(body) = &syntax.body else {
            let Some(oid) =
                change::existing_oid(resolver, name, &syntax, &parameters.args, notices)?
            else {
                return Ok(drop_tag);
            };
            return change::apply(self, ddl, resolver, oid, syntax, behavior, notices);
        };
        let wasm = !body.plpgsql && body.language == Some(b"wasm");
        let sql_source = !wasm && !body.language_c && !body.internal && !body.plpgsql && !body.standard;
        let defer = sql_source
            && !self
                .execution_settings()
                .boolean(variables::Key::CheckFunctionBodies);
        let name = resolver.creation_target(name)?;
        if body.leakproof && !self.execution_settings().superuser() {
            return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                "only superuser can define a leakproof function").into());
        }
        let cost = match body.cost {
            Some(text) => function_cost(text)?,
            None if body.internal || body.language_c => 1.0,
            None => 100.0,
        };
        let procedure = syntax.target == RoutineTarget::Procedure;
        let kind = if procedure {
            ProcedureKind::Procedure
        } else if body.window {
            ProcedureKind::Window
        } else {
            ProcedureKind::Function
        };
        let previous = if body.replace {
            resolver.typed_function_oid(Some(name.schema), name.table, &parameters.args)?
        } else {
            None
        };
        if let Some(previous) = previous {
            let old = resolver.routine_kind(previous)?;
            if old != kind {
                let object = match old {
                    ProcedureKind::Aggregate => "an aggregate function",
                    ProcedureKind::Function => "a function",
                    ProcedureKind::Procedure => "a procedure",
                    ProcedureKind::Window => "a window function",
                };
                let mut error =
                    Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind");
                error.detail = Some(format!(r#""{}" is {object}."#, name.table));
                return Err(error.into());
            }
        }
        let declared = if procedure {
            Some(Oid::VOID)
        } else {
            crate::ddl::declared_type_oid(resolver, body.result)?
        };
        let handler = body
            .language
            .filter(|_| body.plpgsql)
            .map(|language| self.instance.languages.resolve(resolver, language))
            .transpose()?;
        let signature::Returns {
            outputs,
            bindings,
            output_parameters,
            variadic,
            polymorphic_sql,
            polymorphic_block,
            result,
        } = signature::returns(
            resolver,
            &syntax,
            body,
            &parameters,
            declared,
            handler.is_some(),
            notices,
        )?;
        let args = parameters.args;
        if let Some(previous) = previous.filter(|_| kind == ProcedureKind::Function) {
            let (old_result, _) = resolver.routine_result_and_volatility(previous)?;
            if old_result != result.oid() {
                let mut error = Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "cannot change return type of existing function",
                );
                let signature = resolver.object_name(Oid::REGPROCEDURE, previous)?;
                error.hint = Some(format!("Use DROP FUNCTION {signature} first."));
                return Err(error.into());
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
        for argument in &args {
            if argument.is_composite()
                && resolver.temporary_type_dependency(name.schema, argument.oid())?
            {
                atomic::report_temporary(
                    messages,
                    name.table,
                    "type",
                    &resolver.format_type(argument.oid(), None)?,
                );
                break;
            }
        }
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
            if body.returns_set {
                return Err(sql_error::unsupported());
            }
            source = body.symbol.unwrap_or(syntax.name.table.as_text());
            let library = std::str::from_utf8(body.source)?;
            self.validate_native_scalar(ddl.storage().transaction(), library,
                std::str::from_utf8(source)?, &args, &result, body.strict)?;
            native = Some(query::FunctionBody::Native {
                result: result.oid(), library: library.to_owned(),
            });
            None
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
        let row_query = !body.language_c
            && !body.plpgsql
            && !body.internal
            && body.returns_set
            && (result.is_composite() || result.builtin().is_some());
        let returning = !wasm
            && !procedure
            && !body.plpgsql
            && !body.language_c
            && !body.internal
            && result.oid() != Oid::VOID
            && crate::session::parse(body.source, self.compile_settings())
                .is_ok_and(|p| matches!(p.classify(), Ok(crate::Statement::Write(_))));
        let query_body = !wasm
            && !procedure
            && !body.language_c
            && !body.plpgsql
            && !body.returns_set
            && (result.builtin().is_some() || result.is_domain() || result.is_composite())
            && parser::parse(
                body.source,
                crate::statement::postgres_mode(self.compile_settings()),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .ok()
            .is_some_and(|p| {
                (result.oid() == Oid::VOID
                    && (p.root().kind() == parser::NodeKind::CreateTable
                        || (body.atomic
                            && matches!(
                                p.root().kind(),
                                parser::NodeKind::Update | parser::NodeKind::Merge
                            ))))
                    || p.root().as_query().is_some_and(|query| {
                        matches!(result.oid(), Oid::VOID | Oid::RECORD)
                            || (result.is_composite() && (query.projections().count() > 1
                                || query.projections().any(|p| p.expression().as_node().wildcard_path().is_some())))
                            || p.root().expression_nodes().any(|node| node.function_call()
                                .is_some_and(|(_, called, _)| called == name.table))
                            || result.is_domain()
                            || !query.sources().is_empty()
                            || query.limit().is_some()
                            || query
                                .projections()
                                .any(|item| item.node().contains_subquery())
                    })
            });
        let empty_sql = sql_source && body.source.is_empty();
        if !defer && empty_sql && result.oid() != Oid::VOID {
            return Err(super::sql_source::missing_sql_result(
                name.table,
                result.oid(),
                false,
            ));
        }
        let commands = (!defer && sql_source)
            .then(|| parser::routine_commands(body.source, stack()))
            .flatten();
        if let Some(commands) = &commands {
            for command in commands {
                let parser::RoutineCommand::Sql(sql) = command else {
                    continue;
                };
                let Ok((statement, slots)) =
                    self.routine_statement(sql, &names, &args, resolver, name.table)
                else {
                    continue;
                };
                if args.iter().any(SqlType::is_composite) {
                    if let Ok(crate::Statement::Write(write)) = statement.classify() {
                        let access = self.access_for(Some(ddl.storage().transaction()), None)?;
                        let types = slots
                            .iter()
                            .map(|&i| Some(args[i].clone()))
                            .collect::<Vec<_>>();
                        crate::session::write::WritePlan::compile(
                            &access,
                            write,
                            binding::state::Parameters::Prepared(&types),
                        )
                        .map_err(|error| {
                            let start = body
                                .source
                                .windows(sql.len().max(1))
                                .position(|s| s == *sql)
                                .unwrap_or(0);
                            body_error(error, body.source_offset + start)
                        })?;
                    }
                }
                if let Ok(crate::Statement::Ddl(crate::DdlStatement::Call(target, arguments))) =
                    statement.classify()
                {
                    let types = slots
                        .iter()
                        .map(|&i| Some(args[i].clone()))
                        .collect::<Vec<_>>();
                    let call = binding::bind_procedure(
                        resolver,
                        super::opclass::object_name(&target)?,
                        target.table.span().start,
                        arguments,
                        binding::state::Parameters::Prepared(&types),
                        self.compile_settings().binding(b"", false),
                    )?;
                    if !call.output_fields().is_empty() {
                        let mut error = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                                "calling procedures with output arguments is not supported in SQL functions");
                        error.context = Some(format!(r#"SQL function "{}""#, name.table));
                        return Err(error.into());
                    }
                }
            }
        }
        let script = commands.filter(|commands| {
            body.security_definer
                || !config.is_empty()
                || commands.len() > 1
                || (result.oid() == Oid::VOID
                    && !query_body
                    && !row_query
                    && (!procedure || self.validate_sql_body(commands, Oid::VOID).is_ok()))
        });
        if body.security_definer || !config.is_empty() {
            // Expressions run without a session. Keep the routine boundary for identity changes.
            offered = None;
        }
        let mut validate_after_create = false;
        let value = if defer || empty_sql {
            query::FunctionBody::SqlQuery {
                result: result.oid(),
                outputs,
                updates: Vec::new(),
                insert: None,
                select: None,
            }
        } else if body.atomic
            && outputs.is_empty()
            && body.preceding.is_empty()
            && (procedure
                || (result.oid() == Oid::VOID
                    && !body.returns_set
                    && matches!(crate::session::parse(body.source, self.compile_settings())?.classify()?,
                    crate::Statement::Write(write) if write.node.kind() == parser::NodeKind::Insert)))
        {
            let insert = if body.source.is_empty() {
                None
            } else {
                let (parsed, slots) =
                    self.routine_statement(body.source, &names, &args, resolver, name.table)?;
                match parsed.classify()? {
                    crate::Statement::Write(write)
                        if write.node.kind() == parser::NodeKind::Insert =>
                    {
                        let access = self.access_for(Some(ddl.storage().transaction()), None)?;
                        Some(Box::new(atomic::bind_insert(&access, write, slots, &args)?))
                    }
                    crate::Statement::Ddl(crate::DdlStatement::CreateTable(_)) => {
                        return Err(Diagnostic::error(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            "CREATE TABLE is not yet supported in unquoted SQL function body",
                        )
                        .into());
                    }
                    _ => return Err(sql_error::unsupported()),
                }
            };
            query::FunctionBody::SqlQuery {
                result: Oid::VOID,
                outputs: Vec::new(),
                updates: Vec::new(),
                select: None,
                insert,
            }
        } else if let Some(commands) = script {
            if body.returns_set
                || (!procedure && !outputs.is_empty())
                || volatility != Volatility::Volatile
            {
                return Err(sql_error::unsupported());
            }
            self.validate_sql_body(&commands, result.oid())?;
            query::FunctionBody::SqlQuery {
                result: result.oid(),
                outputs,
                updates: Vec::new(),
                insert: None,
                select: None,
            }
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
            query::FunctionBody::SqlQuery {
                result: result.oid(),
                outputs,
                updates: Vec::new(),
                insert: None,
                select: None,
            }
        } else if sql_source && !returning && (query_body || row_query || !outputs.is_empty())
            && crate::session::parse(body.source, self.compile_settings())?
                .classify().is_ok_and(|stmt| matches!(stmt, crate::Statement::Select { explain: None, .. }))
        {
            validate_after_create = true;
            query::FunctionBody::SqlQuery {
                result: result.oid(), outputs, updates: Vec::new(), insert: None, select: None,
            }
        } else if body.atomic_return
            || !body.preceding.is_empty()
            || query_body
            || returning
            || row_query
            || (!body.plpgsql && !outputs.is_empty())
        {
            let tx = ddl.storage().transaction();
            let access = crate::session::Access {
                memory: &self.memory,
                statement: None,
                path: self.search_path(),
                prepared: Some(&self.statements),
                cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
                settings: Some((self.config.as_ref(), self.execution_settings())),
                transaction_micros: Some(self.transaction_timestamp),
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
            if !outputs.is_empty() || result.oid() == Oid::RECORD || returning {
                let scalar;
                let expected = if !outputs.is_empty()
                    || result.oid() == Oid::RECORD
                    || result.is_composite()
                {
                    outputs.as_slice()
                } else {
                    scalar = [(String::new(), result.oid())];
                    &scalar
                };
                self.record_query(
                    &access,
                    body.source,
                    &names,
                    &args,
                    expected,
                    volatility,
                    None,
                )?;
            } else if result.oid() == Oid::VOID {
                let parsed = crate::session::parse(body.source, self.compile_settings())?;
                match parsed.classify()? {
                    crate::Statement::Write(write) if body.atomic && args.is_empty() => {
                        updates = atomic::bind(&access, name, write, messages)
                            .map_err(|err| body_error(err, body.source_offset))?;
                    }
                    crate::Statement::Ddl(crate::DdlStatement::CreateAs { query, .. }) => {
                        // Validate without creating the target or running the source.
                        crate::session::plan_read(&access, query, binding::state::Parameters::Simple,
                            crate::select::ScanParameters::Describe)?;
                    }
                    crate::Statement::Select { .. } => {
                        self.function_query(
                            &access,
                            name.table,
                            body.source,
                            &names,
                            &args,
                            &result,
                            None,
                            None,
                            None,
                        )?;
                    }
                    _ => return Err(sql_error::unsupported()),
                }
            } else {
                self.function_query(
                    &access,
                    name.table,
                    body.source,
                    &names,
                    &args,
                    &result,
                    None,
                    None,
                    None,
                )
                .map_err(|error| match error.downcast::<Diagnostic>() {
                    Ok(mut report) if report.state == SqlState::CANNOT_COERCE => {
                        report.context = Some(format!(r#"SQL function "{}""#, name.table));
                        report.into()
                    }
                    Ok(report) => report.into(),
                    Err(error) => error,
                })?;
            }
            if !body.preceding.is_empty() && (!updates.is_empty() || body.returns_set) {
                return Err(sql_error::unsupported());
            }
            if body.standard && updates.is_empty() {
                let mut bind = |source: &[u8], returns: bool| -> error::Result<_> {
                    let (parsed, slots) =
                        self.routine_statement(source, &names, &args, resolver, name.table)?;
                    let crate::Statement::Select {
                        query,
                        explain: None,
                    } = parsed.classify()?
                    else {
                        return Err(sql_error::unsupported());
                    };
                    let types = slots
                        .iter()
                        .map(|&slot| Some(args[slot].clone()))
                        .collect::<Vec<_>>();
                    let mut statement =
                        atomic::bind_select(&access, name, query, &types, slots, &args, messages)?;
                    statement.returns = returns;
                    Ok(statement)
                };
                let mut preceding = Vec::new();
                for &(source, returns) in &body.preceding {
                    preceding.push(bind(source, returns)?);
                }
                let mut last = bind(body.source, body.atomic_return)?;
                last.preceding = preceding;
                select = Some(last);
            }
            query::FunctionBody::SqlQuery {
                result: result.oid(),
                outputs,
                updates,
                select,
                insert: None,
            }
        } else {
            let expr = {
                let source = scalar.as_deref().unwrap_or(body.source);
                let offset = body.source_offset;
                let mut parsed = parser::parse(
                    source,
                    crate::statement::postgres_mode(self.compile_settings()),
                    parser::ParseMode::Sql,
                    parser::StackBounds {
                        low: 0,
                        high: usize::MAX,
                    },
                )
                .map_err(|failure| {
                    let span = failure.diagnostic.span;
                    let token = source.get(span.start..span.end).unwrap_or_default();
                    let message = if token.is_empty() {
                        "syntax error at end of input".into()
                    } else {
                        format!(
                            r#"syntax error at or near "{}""#,
                            String::from_utf8_lossy(token)
                        )
                    };
                    Diagnostic::error(SqlState::SYNTAX_ERROR, message)
                        .at_offset(offset + span.start)
                })?;
                if let Some((index, position)) = parsed.first_unbound_parameter(args.len()) {
                    return Err(Diagnostic::error(
                        SqlState::UNDEFINED_PARAMETER,
                        format!("there is no parameter ${index}"),
                    )
                    .at_offset(offset + position)
                    .into());
                }
                let mismatch = |detail: &str| {
                    let mut error = Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        format!(
                            "return type mismatch in function declared to return {}",
                            result.oid().display_name()
                        ),
                    );
                    error.detail = Some(detail.to_owned());
                    error.context = Some(format!(r#"SQL function "{}""#, name.table));
                    error
                };
                if !procedure
                    && parsed
                        .root()
                        .as_query()
                        .is_some_and(|query| query.projections().count() > 1)
                {
                    return Err(mismatch("Final statement must return exactly one column.").into());
                }
                let expr = parsed
                    .sql_function_body(&aliases)
                    .ok_or_else(sql_error::unsupported)?;
                if !procedure
                    && !body.internal
                    && !body.plpgsql
                    && expr.kind() == parser::NodeKind::String
                    && !binding::can_assign(
                        &binding::state::Binder::simple(resolver),
                        Oid::TEXT,
                        result.oid(),
                    )?
                {
                    return Err(mismatch("Actual return type is text.").into());
                }
                if procedure {
                    let binder = binding::state::Binder::simple(resolver);
                    let context = self
                        .compile_settings()
                        .binding(name.schema.as_bytes(), false);
                    binding::bind_table_expression(
                        expr,
                        scope,
                        name.table.as_bytes(),
                        context,
                        &binder,
                    )
                } else if result.is_composite() && !body.plpgsql && !body.internal {
                    let binder = binding::state::Binder::simple(resolver);
                    let context = self
                        .compile_settings()
                        .binding(name.schema.as_bytes(), false);
                    let value = binding::bind_table_expression(
                        expr,
                        scope,
                        name.table.as_bytes(),
                        context,
                        &binder,
                    )?;
                    let fields = resolver.composite_fields(result.oid())?;
                    match fields.as_slice() {
                        [(_, ty)]
                            if value.sql_type().is_some_and(|t| {
                                t.oid() != result.oid() && t.oid() != Oid::RECORD
                            }) =>
                        {
                            let field = binding::assignment_expression(&binder, value, ty.clone())?;
                            Ok(query::Expr::Call {
                                sql: None,
                                function: query::Function::Record,
                                operands: vec![field].into(),
                                return_type: result.clone(),
                                nullable: false,
                            })
                        }
                        _ => binding::assignment_expression(&binder, value, result.clone()),
                    }
                } else {
                    self.bind_row_expression(
                        name,
                        resolver,
                        scope,
                        expr,
                        ddl::ExpressionUse::Assignment(result.clone()),
                    )
                }
            };
            let expression = match expr {
                Err(err) => return Err(body_error(err, body.source_offset)),
                Ok(expr) if sql_source && !procedure && calls_user_function(&expr) => {
                    validate_after_create = true;
                    None
                }
                Ok(expr) => Some(expr),
            };
            match expression {
                None => query::FunctionBody::SqlQuery {
                    result: result.oid(),
                    outputs: Vec::new(),
                    updates: Vec::new(),
                    insert: None,
                    select: None,
                },
                Some(expr) => {
                    let expr = if expr
                        .sql_type()
                        .is_some_and(|ty| ty.is_domain() && ty.base_type() == &result)
                    {
                        query::Expr::Call {
                            function: query::Function::Cast,
                            return_type: result.clone(),
                            operands: Box::new([expr]),
                            nullable: true,
                            sql: None,
                        }
                    } else {
                        expr
                    };
                    query::FunctionBody::Expression(Box::new(expr))
                }
            }
        };
        if result.is_composite() && resolver.temporary_type_dependency(name.schema, result.oid())? {
            atomic::report_temporary(
                messages,
                name.table,
                "type",
                &resolver.format_type(result.oid(), None)?,
            );
        } else if let query::FunctionBody::Expression(expr) = &value {
            if let Some((_, kind, relation)) =
                resolver.temporary_relation_dependency(name.schema, expr.regclass_constants())?
            {
                atomic::report_temporary(messages, name.table, kind, &relation);
            }
        }
        let replaced = if body.replace {
            let inputs = args.iter().map(SqlType::oid).collect::<Vec<_>>();
            resolver.function_oid(Some(name.schema), name.table, &inputs)?
        } else {
            None
        };
        let validation = validate_after_create.then(|| {
            let fields = match &value {
                query::FunctionBody::SqlQuery { outputs, .. } => outputs.clone(),
                _ => Vec::new(),
            };
            (names.clone(), args.clone(), result.clone(), fields)
        });
        ddl.create_function(
            name,
            FunctionDefinition {
                variadic,
                outputs: output_parameters,
                kind,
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
        if let Some(oid) = replaced {
            self.routine_records.borrow_mut().invalidate(oid);
        }
        if let Some((names, args, result, outputs)) = validation {
            let access = self.access_for(Some(ddl.storage().transaction()), None)?;
            if !outputs.is_empty() || result.oid() == Oid::RECORD {
                self.record_query(&access, body.source, &names, &args, &outputs, volatility, None)?;
            } else {
                self.function_query(
                    &access, name.table, body.source, &names, &args, &result, None, None, None,
                ).map_err(|error| match error.downcast::<Diagnostic>() {
                    Ok(mut report) if report.state == SqlState::CANNOT_COERCE => {
                        report.context = Some(format!(r#"SQL function "{}""#, name.table));
                        report.into()
                    }
                    Ok(report) => report.into(),
                    Err(error) => error,
                })?;
            }
        }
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
