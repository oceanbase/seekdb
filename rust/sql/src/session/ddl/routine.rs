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
        .join(",");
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

pub(super) fn grant_function(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    let name = super::opclass::object_name(&reference.name)?;
    let omitted = reference.args.is_none();
    let args = reference.args.unwrap_or_default().into_iter()
        .map(|node| signature_type(resolver, node))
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
    ) -> error::Result<&'static str> {
        let name = table_name(crate::TableReference {
            schema: syntax.name.schema.map(parser::Node::as_text),
            name: syntax.name.table.as_text(),
        })?;
        let args = syntax
            .args
            .iter()
            .map(|(_, node)| signature_type(resolver, node))
            .collect::<error::Result<Vec<_>>>()?;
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
        let plpgsql = match body.language {
            None | Some(b"sql") => false,
            Some(b"plpgsql") if body.standard => {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "inline SQL function body only valid for language SQL",
                ).into());
            }
            Some(b"plpgsql") => true,
            Some(b"c" | b"internal") => return Err(sql_error::unsupported()),
            Some(language) => {
                let name = std::str::from_utf8(language)?;
                let message = format!(r#"language "{name}" does not exist"#);
                return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT, message).into());
            }
        };
        let name = resolver.creation_target(name)?;
        use catalog::Oid;
        let invalid = |message| Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, message);
        let mut parameters = Vec::new();
        let mut outputs = Vec::new();
        let mut variadic = false;
        let mut inputs = args.iter();
        for param in &body.parameters {
            let arg = std::str::from_utf8(param.name)?.to_owned();
            let ty = if matches!(param.mode, 'o' | 't') {
                if param.default.is_some() {
                    return Err(invalid("only input parameters can have default values").into());
                }
                signature_type(resolver, param.ty)?
            } else {
                if variadic {
                    return Err(invalid("VARIADIC parameter must be the last input parameter").into());
                }
                let ty = inputs.next().ok_or_else(sql_error::invalid_row)?.clone();
                variadic = param.mode == 'v';
                if variadic && ty.oid().array_element().is_none() {
                    return Err(invalid("VARIADIC parameter must be an array").into());
                }
                ty
            };
            if matches!(param.mode, 'b' | 'o' | 't') {
                if !arg.is_empty() && outputs.iter().any(|(name, _)| *name == arg) {
                    return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                        format!(r#"parameter name "{arg}" used more than once"#)).into());
                }
                outputs.push((arg.clone(), ty.clone()));
            }
            parameters.push((param.mode, arg, ty.oid()));
        }
        let omitted = body.result.kind() == parser::NodeKind::Missing;
        let declared = if omitted { None } else { crate::ddl::declared_type_oid(resolver, body.result)? };
        let result = if !outputs.is_empty() {
            let inferred = if outputs.len() == 1 { outputs[0].1.oid() } else { Oid::RECORD };
            if !omitted && declared != Some(inferred)
                && (declared.is_some() || signature_type(resolver, body.result)?.oid() != inferred) {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("function result type must be {} because of OUT parameters",
                        resolver.format_type(inferred, None)?)).into());
            }
            if outputs.len() == 1 { outputs[0].1.clone() } else { Oid::RECORD.sql_type() }
        } else if omitted {
            return Err(invalid("function result type must be specified").into());
        } else if declared == Some(Oid::VOID) && plpgsql && !body.returns_set {
            Oid::VOID.sql_type()
        } else {
            let mut output = binding::ddl::bind_column_type(1, b"result", body.result, true, true)
                .map_err(crate::ddl::column_error)?;
            crate::ddl::resolve_column_type(resolver, body.result, &mut output)?;
            let result = output.sql_type.ok_or_else(sql_error::unsupported)?;
            if result.builtin().is_some_and(|t| t.pseudo()) || result.is_domain() {
                return Err(sql_error::unsupported());
            }
            result
        };
        // Parameter defaults are analyzed without the routine's argument
        // namespace. Only the body can refer to other input parameters.
        let mut defaults = Vec::new();
        for (node, ty) in body.parameters.iter().filter(|p| !matches!(p.mode, 'o' | 't'))
            .map(|p| p.default).zip(&args) {
            if let Some(node) = node {
                let scope = catalog_types::Table {
                    id: Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    has_triggers: false,
                    columns: Vec::new(),
                };
                defaults.push(self.bind_row_expression(
                    name, resolver, scope, node, ddl::ExpressionUse::FunctionDefault(ty.clone()),
                )?);
            } else if !defaults.is_empty() {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    "input parameters after one with a default value must also have defaults").into());
            }
        }
        let mut names = Vec::new();
        for (arg, _) in &syntax.args {
            let arg = std::str::from_utf8(arg.unwrap_or_default()).map_err(|_| sql_error::syntax())?;
            if !arg.is_empty() && names.iter().any(|n| n == arg) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    format!(r#"parameter name "{arg}" used more than once"#),
                ).into());
            }
            names.push(arg.to_string());
        }
        let (scope, aliases) = argument_scope(&names, &args, name.schema.as_bytes())?;
        let mut notices = Vec::new();
        let stack = || parser::StackBounds {
            low: 0,
            high: usize::MAX,
        };
        let block = plpgsql
            && result.builtin().is_some()
            && parser::anonymous_block(body.source, stack()).is_some_and(|program| {
                if result.oid() == Oid::VOID {
                    return !program.iter().any(|s| matches!(s,
                        parser::BlockStatement::Return(_) | parser::BlockStatement::ReturnQuery(_)));
                }
                if result.oid() == Oid::RECORD {
                    return matches!(program.as_slice(), [parser::BlockStatement::ReturnQuery(_)]);
                }
                matches!(program.last(), Some(parser::BlockStatement::Return(_)))
                    && program.iter().any(|s| {
                        matches!(
                            s,
                            parser::BlockStatement::Execute(_)
                                | parser::BlockStatement::Read { .. }
                                | parser::BlockStatement::ExecuteInto { .. }
                                | parser::BlockStatement::Write(_)
                                | parser::BlockStatement::Utility(_)
                        )
                    })
            });
        let program = if !block && plpgsql {
            parser::scalar_body(body.source, stack())
        } else {
            None
        };
        let scalar = if let Some(program) = program {
            for (format, values) in program.notices {
                let mut arguments = Vec::new();
                for value in values {
                    let name = std::str::from_utf8(&value)?;
                    let slot = match name.strip_prefix('$') {
                        Some(number) => number.parse::<usize>().ok().and_then(|i| i.checked_sub(1)),
                        None => aliases.iter().position(|v| v == name),
                    }
                    .filter(|&i| i < args.len())
                    .ok_or_else(sql_error::syntax)?;
                    arguments.push(slot);
                }
                let parts = notice_parts(&format, arguments.len())?;
                notices.push(query::FunctionNotice { parts, arguments });
            }
            Some(program.result)
        } else {
            None
        };
        let query = super::routine_query::RoutineQuery {
            name: name.table, names: &names, types: &args, result: &result, outputs: &outputs,
        };
        let value = if !plpgsql && (body.returns_set || outputs.len() > 1) {
            let parsed = crate::session::parse(body.source, self.compile_settings())?;
            query.definition(self, &parsed, body.standard)?
        } else if block {
            query::FunctionBody::Block {
                result: result.oid(),
                outputs: outputs.into_iter().map(|(name, ty)| (name, ty.oid())).collect(),
            }
        } else if plpgsql && scalar.is_none() {
            if result.builtin().is_some() { return Err(sql_error::unsupported()); }
            let program = parser::record_body(
                body.source,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .ok_or_else(sql_error::unsupported)?;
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
                return_type: result.clone(),
                operands: values.into(),
                nullable: false,
                sql: None,
            }))
        } else {
            let parsed = crate::session::parse(
                scalar.as_deref().unwrap_or(body.source),
                self.compile_settings(),
            )
            .map_err(|_| sql_error::syntax())?;
            let expression_only = plpgsql;
            let rewritten;
            let expr = match parsed.sql_function_body() {
                Some((expr, _)) if !expression_only && expr.contains_subquery() => None,
                Some((expr, 0)) => Some(expr),
                Some((expr, _)) => {
                    rewritten = expr.with_sql_function_parameters(&aliases);
                    rewritten.as_ref()
                }
                None => None,
            };
            if expression_only {
                let value = self.bind_row_expression(
                    name, resolver, scope, expr.ok_or_else(sql_error::unsupported)?,
                    ddl::ExpressionUse::Assignment(result.clone()),
                )?;
                query::FunctionBody::Expression(Box::new(value))
            } else {
                let expression = match expr {
                    Some(expr) => query.try_expression(self.compile_settings(), resolver, scope, expr)?,
                    None => None,
                };
                match expression {
                    Some(body) => body,
                    None => query.definition(self, &parsed, body.standard)?,
                }
            }
        };
        let volatility = match body.volatility {
            parser::FunctionVolatility::Immutable => Volatility::Immutable,
            parser::FunctionVolatility::Stable => Volatility::Stable,
            parser::FunctionVolatility::Volatile => Volatility::Volatile,
        };
        ddl.create_function(
            name,
            FunctionDefinition {
                replace: body.replace,
                defaults,
                standard: body.standard,
                atomic: body.atomic,
                plpgsql,
                strict: body.strict,
                notices,
                args,
                parameters,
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

pub(super) fn argument_scope(
    names: &[String], args: &[SqlType], schema: &[u8],
) -> error::Result<(catalog_types::Table, Vec<String>)> {
    let mut columns = Vec::new();
    let mut aliases = Vec::new();
    for (i, (arg, ty)) in names.iter().zip(args).enumerate() {
        let alias = if arg.is_empty() {
            format!("${}", i + 1)
        } else {
            arg.clone()
        };
        columns.push(catalog_types::Column {
            id: i as u64 + 1,
            name: alias.as_bytes().to_vec(),
            width: catalog_types::ColumnWidth::Default,
            visibility: catalog_types::ColumnVisibility::Visible,
            not_null_for_read: false,
            generated: false,
            auto_increment: false,
            column_type: binding::column_type(ty.clone(), true)?,
        });
        aliases.push(alias);
    }
    let scope = catalog_types::Table {
        id: catalog::Oid::INVALID,
        schema: schema.to_vec(),
        version: std::num::NonZeroU64::MIN,
        has_triggers: false,
        columns,
    };
    Ok((scope, aliases))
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
        return Err(sql_error::syntax());
    }
    parts.push(part);
    Ok(parts)
}
