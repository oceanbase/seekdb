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

use super::{table_name, Ddl, Notices, Session};
use catalog::{FunctionDefinition, Resolver};
use ddl::DropBehavior;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::Volatility, SqlType};

pub(super) use crate::ddl::signature_type;

pub(super) fn resolve_function(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    args: &[SqlType],
    omitted_signature: bool,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<Option<catalog::Oid>> {
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let types = args
        .iter()
        .map(|t| resolver.format_type(t.oid(), None))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let qualified = schema.map_or_else(|| name.table.to_owned(), |ns| format!("{ns}.{}", name.table));
    let label = format!("function {qualified}({types})");
    let target = if omitted_signature {
        match resolver.procedure_oids(schema, name.table)?.as_slice() {
            [] => None,
            [oid] => Some(*oid),
            _ => {
                let mut report = Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"function name "{qualified}" is not unique"#));
                report.hint = Some("Specify the argument list to select the function unambiguously.".into());
                return Err(report.into());
            }
        }
    } else {
        resolver.typed_function_oid(schema, name.table, args)?
    };
    let Some(oid) = target else {
        if if_exists {
            notices.push((
                SqlState::SUCCESSFUL_COMPLETION,
                format!("{label} does not exist, skipping"),
            ));
            return Ok(None);
        }
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            if omitted_signature {
                format!(r#"could not find a function named "{qualified}""#)
            } else {
                format!("{label} does not exist")
            },
        )
        .into());
    };
    Ok(Some(oid))
}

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

pub(super) fn function_reference(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    let name = super::opclass::object_name(&reference.name)?;
    let omitted = reference.args.is_none();
    let args = reference.args.unwrap_or_default().into_iter()
        .map(|node| argument_type(resolver, node, true))
        .collect::<error::Result<Vec<_>>>()?;
    resolve_function(resolver, name, &args, omitted, false, notices)?
        .ok_or_else(sql_error::unsupported)
}

impl Session {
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
            schema: syntax.name.schema.map(parser::Node::as_text),
            name: syntax.name.table.as_text(),
        })?;
        let allow_polymorphic = syntax.body.as_ref().is_none_or(|body| body.plpgsql);
        let mut args = Vec::with_capacity(syntax.args.len());
        let mut output_types = Vec::new();
        for (node, input, output) in syntax.parameter_types() {
            let ty = match referenced_column_type(resolver, node, true, notices)? {
                Some(ty) => ty,
                None => argument_type(resolver, node, allow_polymorphic)?,
            };
            if output {
                output_types.push(ty.builtin().ok_or_else(sql_error::unsupported)?);
            }
            if input {
                args.push(ty);
            }
        }
        let Some(body) = syntax.body else {
            let Some(oid) = resolve_function(
                resolver, name, &args, syntax.omitted_signature, syntax.if_exists, notices,
            )? else { return Ok("DROP FUNCTION") };
            if let Some(schema) = syntax.set_schema {
                ddl.transfer(catalog::SchemaObject::Procedure(oid), std::str::from_utf8(schema)?)?;
                return Ok("ALTER FUNCTION");
            }
            if let Some(strict) = syntax.alter_strict {
                ddl.set_function_strict(oid, strict)?;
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
            return Ok("DROP FUNCTION");
        };
        let name = resolver.creation_target(name)?;
        use catalog::Oid;
        let variadic = if let Some(index) = body.variadic {
            if index + 1 != args.len() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "VARIADIC parameter must be the last input parameter")
                    .at_offset(syntax.args[index + 1].1.span().start).into());
            }
            match args[index].oid() {
                Oid::ANYARRAY => Oid::ANYELEMENT,
                Oid::ANYCOMPATIBLEARRAY => Oid::ANYCOMPATIBLE,
                ty => ty.array_element().ok_or_else(|| Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION, "VARIADIC parameter must be an array",
                ).at_offset(syntax.args[index].1.span().start))?,
            }
        } else {
            Oid::INVALID
        };
        let mut outputs = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        let mut bindings = Vec::new();
        for (&(position, inout, name, _), ty) in body.outputs.iter().zip(output_types) {
            bindings.push(query::PlOutput { position, inout });
            if !name.is_empty() && (!used.insert(name) || (!inout && syntax.args.iter().any(|(arg, _)| *arg == Some(name)))) {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{}\" used more than once", std::str::from_utf8(name)?)).into());
            }
            outputs.push((std::str::from_utf8(name)?.to_string(), ty));
        }
        let reference = referenced_column_type(resolver, body.result, false, notices)?;
        let declared = crate::ddl::declared_type_oid(resolver, body.result)?;
        let result = match declared {
            _ if body.plpgsql && body.result.kind() == parser::NodeKind::Missing => {
                match outputs.as_slice() {
                    [(_, ty)] => ty.sql_type(),
                    _ => Oid::RECORD.sql_type(),
                }
            }
            Some(Oid::RECORD) if body.plpgsql && !body.returns_set && outputs.is_empty() => Oid::RECORD.sql_type(),
            Some(Oid::VOID) if body.plpgsql && !body.returns_set && outputs.is_empty() => Oid::VOID.sql_type(),
            Some(Oid::RECORD) if body.plpgsql && outputs.len() != 1 => Oid::RECORD.sql_type(),
            _ if body.plpgsql && (outputs.len() == 1 || reference.is_some()) => {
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
            _ if !outputs.is_empty() => return Err(sql_error::unsupported()),
            Some(oid) if body.plpgsql && oid.family().is_some() => oid.sql_type(),
            _ => {
                let mut output = binding::ddl::bind_column_type(1, b"result", body.result, true, true)
                    .map_err(crate::ddl::column_error)?;
                crate::ddl::resolve_column_type(resolver, body.result, &mut output)?;
                let result = output.sql_type.ok_or_else(sql_error::unsupported)?;
                if result.builtin().is_some_and(|t| t.pseudo())
                    || (result.is_domain() && (!body.plpgsql || body.returns_set))
                {
                    return Err(sql_error::unsupported());
                }
                result
            }
        };
        for oid in std::iter::once(result.oid()).chain(outputs.iter().map(|(_, ty)| *ty)) {
            if let Some(required) = oid.missing_polymorphic_input(&args) {
                let mut error = Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "cannot determine result data type");
                error.detail = Some(format!(
                    "A result of type {} requires at least one input of type {required}.", oid.name()));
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
                    has_triggers: false,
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
        let polymorphic = args.iter().any(|ty| ty.oid().family().is_some());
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
            if polymorphic {
                continue;
            }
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
            has_triggers: false,
            columns,
        };
        let stack = super::block::stack_bounds;
        let volatility = match body.volatility {
            parser::FunctionVolatility::Immutable => Volatility::Immutable,
            parser::FunctionVolatility::Stable => Volatility::Stable,
            parser::FunctionVolatility::Volatile => Volatility::Volatile,
        };
        let composite = body.plpgsql && result.is_composite();
        let record = if composite && !body.returns_set && !polymorphic { parser::record_body(body.source, stack()) } else { None };
        let program = if body.plpgsql && record.is_none() {
            let program = super::block::Program::compile_function(
                resolver, body.source, name.table, &names, &args, super::block::ReturnSpec {
                    ty: result.base_type().oid(), returns_set: body.returns_set, outputs: &outputs, bindings: &bindings,
                },
            ).map_err(|error| super::block::locate_body(error, body.source, body.source_span))?;
            program.check_shadows(self, body.source, body.source_span)?;
            Some(program)
        } else {
            None
        };
        // Index keys and stored constraints run without session services.
        let projection = |source: &[u8]| -> error::Result<Option<query::Expr>> {
            let mut parsed = parser::parse(
                source, crate::statement::postgres_mode(self.compile_settings()),
                parser::ParseMode::Sql, stack(),
            ).map_err(|_| sql_error::syntax())?;
            let Some(expr) = parsed.sql_function_body(&aliases) else { return Ok(None) };
            self.bind_row_expression(name, resolver, scope.clone(), expr,
                ddl::ExpressionUse::Assignment(result.clone())).map(Some)
        };
        let mut notices = Vec::new();
        let mut binding = None;
        let value = if let Some(module) = body.wasm_module {
            self.require_extension_admin(resolver)?;
            if !body.strict || body.returns_set || !defaults.is_empty() {
                return Err(sql_error::unsupported());
            }
            let module = match module {
                b"MODULE_PATHNAME" => installation.and_then(|i| i.module).ok_or_else(sql_error::unsupported)?,
                path => std::str::from_utf8(path)?,
            };
            binding = Some(module.to_owned());
            self.bind_wasm(module, std::str::from_utf8(body.source)?, &args, result.oid())?
        } else if let Some(program) = program {
            let mut stored = None;
            if let Some((sql, messages)) = program.stored_expression().filter(|_| {
                outputs.is_empty() && !body.returns_set && !polymorphic
                    && !result.is_domain() && result.oid() != Oid::RECORD
                    && (!composite || volatility == Volatility::Immutable)
            }) {
                match projection(&sql) {
                    Ok(Some(expr)) if !calls_user_function(&expr) => {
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
        } else if let Some(program) = record {
            if body.returns_set
                || resolver.type_oid(program.schema.as_deref(), &program.ty)?
                    != Some(result.oid())
            {
                return Err(sql_error::unsupported());
            }
            let fields = resolver.composite_fields(result.oid())?;
            let mut values = vec![query::Expr::Null; fields.len()];
            let mut assigned = std::collections::BTreeSet::new();
            for (field, expr) in program.fields {
                let (slot, (_, ty)) = fields
                    .iter()
                    .enumerate()
                    .find(|(_, (n, _))| n == &field)
                    .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
                if !assigned.insert(slot) {
                    return Err(sql_error::unsupported());
                }
                values[slot] = self.bind_row_expression(
                    name,
                    resolver,
                    scope.clone(),
                    &expr,
                    ddl::ExpressionUse::Assignment(ty.clone()),
                )?;
            }
            query::FunctionBody::Expression(Box::new(query::Expr::Call {
                function: query::Function::Record,
                return_type:result.clone(),
                operands: values.into(),
                nullable:false,
                sql: None,
            }))
        } else if let Some(expr) = projection(body.source)? {
            query::FunctionBody::Expression(Box::new(expr))
        } else if !body.standard && !body.returns_set && result.builtin().is_some() {
            self.validate_sql_source(ddl, body.source, &args, result.oid())
                .map_err(|error| super::block::locate_body(error, body.source, body.source_span))?;
            query::FunctionBody::SqlSource(result.oid())
        } else {
            return Err(sql_error::unsupported());
        };
        ddl.create_function(
            name,
            FunctionDefinition {
                module: binding,
                extension: installation.map(|i| i.oid),
                replace: body.replace,
                defaults,
                standard: body.standard,
                atomic: body.atomic,
                plpgsql: body.plpgsql,
                strict: body.strict,
                parallel: body.parallel,
                leakproof: body.leakproof,
                notices,
                args,
                variadic,
                names,
                result,
                returns_set: body.returns_set,
                volatility,
                source: std::str::from_utf8(body.source)
                    .map_err(|_| sql_error::syntax())?
                    .into(),
                body: value,
            },
        )?;
        Ok("CREATE FUNCTION")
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

pub(super) fn notice_parts(format: &[u8], arguments: usize) -> error::Result<Vec<String>> {
    let mut chars = std::str::from_utf8(format)?.chars().peekable();
    let mut part = String::new();
    let mut parts = Vec::new();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next_if_eq(&'%').is_none() {
            parts.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    if parts.len() != arguments {
        let count = if parts.len() < arguments { "many" } else { "few" };
        return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
            format!("too {count} parameters specified for RAISE")).into());
    }
    parts.push(part);
    Ok(parts)
}
