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
use sql_types::postgres::routines::RoutineTarget;
use ddl::DropBehavior;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::Volatility, SqlType};

pub(super) use crate::ddl::signature_type;

pub(super) fn resolve_function(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    args: &[SqlType],
    kind: RoutineTarget,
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
    let kind = kind.label();
    let label = format!("{kind} {qualified}({types})");
    let target = if omitted_signature {
        match resolver.procedure_oids(schema, name.table)?.as_slice() {
            [] => None,
            [oid] => Some(*oid),
            _ => {
                let mut report = Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"{kind} name "{qualified}" is not unique"#));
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
    let oid = resolve_function(resolver, name, &args, kind, omitted, false, notices)?
        .ok_or_else(sql_error::unsupported)?;
    check_routine_kind(resolver, oid, kind, true)?;
    Ok(oid)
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
        let procedure = syntax.kind == RoutineTarget::Procedure;
        let Some(body) = syntax.body else {
            let drop_tag = match syntax.kind {
                RoutineTarget::Procedure => "DROP PROCEDURE",
                RoutineTarget::Aggregate => "DROP AGGREGATE",
                _ => "DROP FUNCTION",
            };
            let Some(oid) = resolve_function(
                resolver, name, &args, syntax.kind, syntax.omitted_signature, syntax.if_exists, notices,
            )? else { return Ok(drop_tag) };
            check_routine_kind(resolver, oid, syntax.kind, false)?;
            if let Some(owner) = syntax.set_owner {
                ddl.change_function_owner(oid, std::str::from_utf8(owner)?)?;
                return Ok("ALTER FUNCTION");
            }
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
            return Ok(drop_tag);
        };
        let name = resolver.creation_target(name)?;
        use catalog::Oid;
        let declared = if procedure { Some(Oid::VOID) } else { crate::ddl::declared_type_oid(resolver, body.result)? };
        let mut outputs = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for &(name, node) in &body.outputs {
            if !used.insert(name) || syntax.args.iter().any(|(arg, _)| *arg == Some(name)) {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{}\" used more than once", std::str::from_utf8(name)?)).into());
            }
            let ty = signature_type(resolver, node)?.builtin().ok_or_else(sql_error::unsupported)?;
            outputs.push((std::str::from_utf8(name)?.to_string(), ty));
        }
        let result = match declared {
            Some(Oid::JSON) if outputs.is_empty() => Oid::JSON.sql_type(),
            Some(Oid::VOID) if !body.internal && !body.returns_set && outputs.is_empty() => Oid::VOID.sql_type(),
            Some(Oid::RECORD) if body.plpgsql && body.returns_set && outputs.len() >= 2 => Oid::RECORD.sql_type(),
            _ if !outputs.is_empty() => return Err(sql_error::unsupported()),
            _ => {
                let mut output = binding::ddl::bind_column_type(1, b"result", body.result, true, true)
                    .map_err(crate::ddl::column_error)?;
                crate::ddl::resolve_column_type(resolver, body.result, &mut output)?;
                let result = output.sql_type.ok_or_else(sql_error::unsupported)?;
                if result.builtin().is_some_and(|t| t.pseudo()) {
                    return Err(sql_error::unsupported());
                }
                result
            }
        };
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
            has_triggers: false,
            columns,
        };
        let mut notices = Vec::new();
        let stack = || parser::StackBounds {
            low: 0,
            high: usize::MAX,
        };
        let block = body.plpgsql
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
        let program = if !block && body.plpgsql {
            parser::scalar_body(body.source, stack())
        } else {
            None
        };
        let bind_scalar = |source: &[u8], usage| {
            let mut parsed = parser::parse(
                source, crate::statement::postgres_mode(self.compile_settings()),
                parser::ParseMode::Sql, stack(),
            ).map_err(|_| sql_error::syntax())?;
            let expr = parsed.sql_function_body(&aliases).ok_or_else(sql_error::unsupported)?;
            self.bind_row_expression(name, resolver, scope.clone(), expr, usage)
        };
        let mut assertions = Vec::new();
        let scalar = if let Some(program) = program {
            for (condition, message) in program.assertions {
                assertions.push(query::FunctionAssertion {
                    condition: bind_scalar(&condition, ddl::ExpressionUse::Check)?,
                    message: message.as_deref()
                        .map(|expr| bind_scalar(expr, ddl::ExpressionUse::Routine)).transpose()?,
                });
            }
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
        let commands = if !body.plpgsql && !body.internal && !body.standard && !procedure {
            parser::routine_commands(body.source, stack())
        } else { None };
        let sql_block = !body.plpgsql && !procedure && (body.security_definer || result.oid() == Oid::VOID
            || commands.as_ref().is_some_and(|statements| statements.len() > 1));
        let guarded = body.plpgsql && parser::guarded_return(body.source, stack()).is_some();
        if (body.security_definer || body.errors_only) && !(sql_block || guarded) {
            return Err(sql_error::unsupported());
        }
        let value = if guarded {
            if body.returns_set || !outputs.is_empty() || result.oid() == Oid::VOID {
                return Err(sql_error::unsupported());
            }
            query::FunctionBody::Block { result: result.oid(), outputs: vec![] }
        } else if sql_block {
            if body.standard || body.internal || body.returns_set || body.strict || !outputs.is_empty()
                || !matches!(body.volatility, parser::FunctionVolatility::Volatile)
            {
                return Err(sql_error::unsupported());
            }
            let commands = commands.ok_or_else(sql_error::syntax)?;
            self.validate_sql_body(&commands, result.oid())?;
            query::FunctionBody::Block { result: result.oid(), outputs: vec![] }
        } else if body.internal {
            internal_body(body.source, &scope.columns, &result)?
        } else if block {
            query::FunctionBody::Block { result: result.oid(), outputs }
        } else {
            let expr = if body.plpgsql && scalar.is_none() {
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
                query::Expr::Call {
                    function: query::Function::Record,
                    return_type:result.clone(),
                    operands: values.into(),
                    nullable:false,
                    sql: None,
                }
            } else {
                let usage = if procedure || result.is_domain() {
                    ddl::ExpressionUse::Routine
                } else {
                    ddl::ExpressionUse::Assignment(result.clone())
                };
                let bound = bind_scalar(scalar.as_deref().unwrap_or(body.source), usage)?;
                if bound.sql_type().is_some_and(|ty| ty.is_domain() && ty.base_type() == &result) {
                    query::Expr::Call {
                        function: query::Function::Cast, return_type: result.clone(),
                        operands: Box::new([bound]), nullable: true, sql: None,
                    }
                } else if result.is_domain() && bound.sql_type().as_ref() != Some(&result) {
                    if bound.sql_type().as_ref() != Some(result.base_type()) {
                        return Err(sql_error::unsupported());
                    }
                    query::Expr::Call {
                        function: query::Function::DomainCast(result.oid()), return_type: result.clone(),
                        operands: Box::new([bound]), nullable: true, sql: None,
                    }
                } else { bound }
            };
            query::FunctionBody::Expression(Box::new(expr))
        };
        let volatility = match body.volatility {
            parser::FunctionVolatility::Immutable => Volatility::Immutable,
            parser::FunctionVolatility::Stable => Volatility::Stable,
            parser::FunctionVolatility::Volatile => Volatility::Volatile,
        };
        ddl.create_function(
            name,
            FunctionDefinition {
                procedure,
                security_definer: body.security_definer,
                errors_only: body.errors_only,
                replace: body.replace,
                defaults,
                standard: body.standard,
                atomic: body.atomic,
                plpgsql: body.plpgsql,
                internal: body.internal,
                strict: body.strict,
                assertions,
                notices,
                args,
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
        Ok(if procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" })
    }
}

// Resolve internal names only against executable builtins. Never interpret an
// internal symbol as SQL or resolve it through a user-controlled search path.
fn internal_body(
    source: &[u8], columns: &[catalog_types::Column], result: &SqlType,
) -> error::Result<query::FunctionBody> {
    use sql_types::postgres::{builtins::PROCEDURES, routines::ProcedureKind};
    let signature = PROCEDURES.iter().find(|p| {
        p.name.as_bytes() == source && p.result == result.oid()
            && p.kind == ProcedureKind::Function && p.executable && !p.support_only
            && p.args.iter().copied().eq(columns.iter().map(|c| c.column_type.sql_type.oid()))
    }).ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
        format!(r#"there is no built-in function named "{}""#, String::from_utf8_lossy(source))))?;
    let operands = columns.iter().map(|column| query::Expr::Column(query::ColumnRef::Column(query::Var {
        relation: query::RelationIndex(0),
        identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(column.id)),
        column_type: column.column_type.clone(),
        width: column.width,
        generated: false,
    }))).collect();
    Ok(query::FunctionBody::Expression(Box::new(query::Expr::Call {
        function: query::Function::Procedure(query::ProcedureRef {
            oid: signature.oid, operator: None, null_behavior: signature.null_behavior, volatility: signature.volatility,
        }),
        operands, return_type: result.clone(), nullable: true, sql: None,
    })))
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
