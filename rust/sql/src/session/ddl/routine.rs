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
use super::{Ddl, Notices, Session};
use catalog::{FunctionDefinition, Oid, Resolver};
use ddl::DropBehavior;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::{ProcedureKind, Volatility}, SqlType};
use parser::RoutineTarget;

use ::ddl::command::routine::{argument_type, referenced_column_type};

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
        let compiler = Compiler { session: self, ddl, installation };
        ::ddl::command::routine::execute(
            ddl, &compiler, resolver, syntax, behavior, notices,
            installation.map(|i| (i.schema, i.oid)), self.execution_settings().superuser(),
        )
    }
}

struct Compiler<'a, 'db> {
    session: &'a Session,
    ddl: &'a Ddl<'db>,
    installation: Option<&'a super::extension::Installation<'a>>,
}

impl ::ddl::command::routine::Compiler for Compiler<'_, '_> {
    fn settings(&self, nodes: &[parser::Node]) -> error::Result<Vec<String>> {
        Ok(self.session.function_settings(nodes)?.into_iter()
            .map(|(key, value)| format!("{}={value}", key.name())).collect())
    }

    fn setting(&self, node: &parser::Node) -> error::Result<(&'static str, Option<String>)> {
        let key = Session::session_key(node.as_text())?;
        let mut options = self.session.function_settings(std::slice::from_ref(node))?;
        Ok((key.name(), options.pop().map(|(_, value)| value)))
    }

    fn compile(&self, resolver: Resolver<'_, '_>, name: catalog::TableName<'_>,
        definition: ::ddl::command::routine::Definition<'_>, notices: &mut Notices,
    ) -> error::Result<FunctionDefinition> {
        self.session.compile_routine(self.ddl, resolver, name, definition, notices, self.installation)
    }
}

impl Session {
    fn compile_routine(
        &self, ddl: &Ddl<'_>, resolver: Resolver<'_, '_>, name: catalog::TableName<'_>,
        definition: ::ddl::command::routine::Definition<'_>, notices: &mut Notices,
        installation: Option<&super::extension::Installation<'_>>,
    ) -> error::Result<FunctionDefinition> {
        let ::ddl::command::routine::Definition { syntax, body, args, output_types, config, cost } = definition;
        let procedure = syntax.target == RoutineTarget::Procedure;
        let declared = if procedure { Some(Oid::VOID) } else { ::ddl::command::declared_type_oid(resolver, body.result)? };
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
                let mut output = ::ddl::command::columns::bind_column_type(1, b"result", body.result, true, true)
                    .map_err(::ddl::command::column_error)?;
                ::ddl::command::resolve_column_type(resolver, body.result, &mut output)?;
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
        Ok(FunctionDefinition {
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
                config,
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
        })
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
