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

//! Validate the declaration and construct the catalog row. A language
//! compiler receives the resolved signature and produces only the body.
use super::{function_volatility, Compiler, Definition, Notices};
use crate::host::Execution;
use binding::declaration::signature_type;
use catalog::{FunctionDefinition, Oid, Resolver};
use parser::RoutineTarget;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::{ProcedureKind, RoutineLanguage, Volatility};
use sql_types::SqlType;

pub(super) fn argument_type(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    allow_polymorphic: bool,
) -> error::Result<SqlType> {
    if allow_polymorphic {
        if let Some(oid) =
            binding::declaration::declared_type_oid(resolver, node)?.filter(|oid| oid.family().is_some())
        {
            return Ok(oid.sql_type());
        }
    }
    signature_type(resolver, node)
}

pub(super) fn referenced_column_type(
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
                return Err(Diagnostic::error(
                    SqlState::INVALID_SCHEMA_NAME,
                    format!(r#"schema "{schema}" does not exist"#),
                )
                .into());
            }
        }
        return Err(
            Diagnostic::error(SqlState::UNDEFINED_TABLE, format!(r#"relation "{label}" does not exist"#)).into()
        );
    };
    let row_type = resolver.type_oid(Some(relation.name().schema), table)?.ok_or_else(sql_error::unsupported)?;
    let Some((_, ty)) = resolver.composite_fields(row_type)?.into_iter().find(|(name, _)| name == field) else {
        let error = Diagnostic::error(
            SqlState::UNDEFINED_COLUMN,
            format!(r#"column "{field}" of relation "{table}" does not exist"#),
        );
        return Err(if parameter { error.at_offset(node.span().start).into() } else { error.into() });
    };
    let oid = ty.oid();
    notices.push((
        SqlState::SUCCESSFUL_COMPLETION,
        format!("type reference {label}.{field}%TYPE converted to {}", resolver.format_type(oid, None)?),
    ));
    match oid.as_builtin() {
        Some(builtin) if !builtin.pseudo() => Ok(Some(builtin.sql_type())),
        None if ty.is_composite() => Ok(Some(ty)),
        _ => Err(sql_error::unsupported()),
    }
}

/// Inputs to a language compiler after checking the signature. Parameter
/// defaults are bound before names can enter the body's scope.
pub struct Body<'a, H> {
    pub syntax: &'a parser::SqlBodySyntax<'a>,
    pub args: &'a [SqlType],
    pub names: &'a [String],
    pub result: &'a SqlType,
    pub outputs: Vec<(String, Oid)>,
    pub bindings: Vec<query::PlOutput>,
    pub procedure: bool,
    pub polymorphic: bool,
    pub volatility: Volatility,
    pub has_defaults: bool,
    pub has_settings: bool,
    pub module: Option<&'a str>,
    pub handler: Option<H>,
}

/// Language-specific executable content and the source text to store with it.
pub struct CompiledBody<'a> {
    pub body: query::FunctionBody,
    pub language: RoutineLanguage,
    pub source: &'a [u8],
    pub assertions: Vec<query::FunctionAssertion>,
    pub notices: Vec<query::FunctionNotice>,
}

impl Definition<'_> {
    fn outputs(&self) -> error::Result<(Vec<(String, Oid)>, Vec<query::PlOutput>)> {
        let mut outputs = Vec::new();
        let mut bindings = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for ((&(name, _), &(position, inout)), ty) in
            self.body.outputs.iter().zip(&self.body.output_bindings).zip(self.output_types.iter().copied())
        {
            bindings.push(query::PlOutput { position, inout });
            if !name.is_empty()
                && (!used.insert(name) || (!inout && self.syntax.args.iter().any(|(arg, _)| *arg == Some(name))))
            {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{}\" used more than once", std::str::from_utf8(name)?),
                )
                .into());
            }
            outputs.push((std::str::from_utf8(name)?.to_string(), ty));
        }
        Ok((outputs, bindings))
    }

    fn result_type(
        &self,
        resolver: Resolver<'_, '_>,
        declared: Option<Oid>,
        outputs: &[(String, Oid)],
        procedural: bool,
        notices: &mut Notices,
    ) -> error::Result<(SqlType, bool)> {
        let procedure = self.syntax.target == RoutineTarget::Procedure;
        let args = &self.args;
        let body = &self.body;
        let array_signature = args.iter().any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY));
        let polymorphic_sql = (array_signature
            || args.iter().any(|ty| matches!(ty.oid(), Oid::ANYELEMENT | Oid::ANYCOMPATIBLE)))
            && !body.language_c
            && !body.internal
            && !body.plpgsql
            && !body.standard;
        let polymorphic_block = procedural && args.iter().any(|ty| ty.oid().pseudo());
        if array_signature && !polymorphic_sql && !polymorphic_block {
            return Err(sql_error::unsupported());
        }
        // An omitted RETURNS clause points at the sole OUT parameter.
        // Its type has already been resolved (and any %TYPE notice emitted).
        let implicit_output =
            matches!(body.outputs.as_slice(), [(_, node)] if node.span().start == body.result.span().start);
        let reference =
            if implicit_output { None } else { referenced_column_type(resolver, body.result, false, notices)? };
        let result = match declared {
            _ if !procedure
                && procedural
                && (implicit_output || body.result.kind() == parser::NodeKind::Missing) =>
            {
                match outputs {
                    [(_, ty)] => ty.sql_type(),
                    _ => Oid::RECORD.sql_type(),
                }
            }
            Some(Oid::RECORD) if procedural && outputs.len() != 1 => Oid::RECORD.sql_type(),
            _ if (procedural && outputs.len() == 1) || reference.is_some() => {
                let ty = match reference {
                    Some(ty) => ty,
                    None => argument_type(resolver, body.result, true)?,
                };
                let required = match outputs {
                    [] => ty.oid(),
                    [(_, oid)] => *oid,
                    _ => Oid::RECORD,
                };
                if ty.oid() != required {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        format!(
                            "function result type must be {} because of OUT parameters",
                            resolver.format_type(required, None)?
                        ),
                    )
                    .into());
                }
                ty
            }
            Some(oid) if procedural && outputs.is_empty() && oid.family().is_some() => oid.sql_type(),
            Some(oid @ (Oid::ANYELEMENT | Oid::ANYARRAY | Oid::ANYCOMPATIBLE | Oid::ANYCOMPATIBLEARRAY))
                if (polymorphic_sql || polymorphic_block) && outputs.is_empty() =>
            {
                oid.sql_type()
            }
            Some(Oid::ANYELEMENT) if (body.language_c || body.window) && outputs.is_empty() => {
                if !args.iter().any(|ty| ty.oid() == Oid::ANYELEMENT) {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        "cannot determine result data type",
                    )
                    .into());
                }
                Oid::ANYELEMENT.sql_type()
            }
            Some(Oid::VOID) if !body.language_c && !body.internal && !body.returns_set && outputs.is_empty() => {
                Oid::VOID.sql_type()
            }
            Some(Oid::RECORD) if !body.language_c && !body.internal && outputs.len() >= 2 => {
                Oid::RECORD.sql_type()
            }
            _ if !outputs.is_empty() => return Err(sql_error::unsupported()),
            _ => {
                let result = binding::declaration::declaration_type(resolver, body.result, b"result")?;
                if result.builtin().is_some_and(|t| t.pseudo())
                    || (result.is_domain()
                        && (body.returns_set
                            || body.language_c
                            || body.internal
                            || body.standard
                            || (result.base_type().builtin().is_none()
                                && (body.plpgsql || !result.base_type().is_composite()))))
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
        if procedural {
            for oid in std::iter::once(result.oid()).chain(outputs.iter().map(|(_, ty)| *ty)) {
                if let Some(required) = oid.missing_polymorphic_input(args) {
                    let mut error = Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        "cannot determine result data type",
                    );
                    error.detail = Some(format!(
                        "A result of type {} requires at least one input of type {required}.",
                        oid.name()
                    ));
                    return Err(error.into());
                }
            }
        }
        Ok((result, polymorphic_sql || polymorphic_block))
    }

    fn defaults(
        &self,
        compiler: &impl Execution,
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'_>,
    ) -> error::Result<Vec<query::Expr>> {
        // Parameter defaults are analyzed without the routine's argument
        // namespace. Only the body can refer to other input parameters.
        let mut defaults = Vec::new();
        for (node, ty) in self.body.defaults.iter().zip(&self.args) {
            if let Some(node) = node {
                let scope = catalog_types::Table {
                    id: Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    columns: Vec::new(),
                };
                defaults.push(binding::bind_row_expression(
                    node,
                    scope,
                    name.table.as_bytes(),
                    compiler.binding(name.schema),
                    &binding::state::Binder::simple(resolver),
                    query::RowExpressionKind::Assignment(ty.clone()),
                )?);
            } else if !defaults.is_empty() {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "input parameters after one with a default value must also have defaults",
                )
                .into());
            }
        }
        Ok(defaults)
    }

    fn input_names(&self) -> error::Result<Vec<String>> {
        let mut names = Vec::with_capacity(self.args.len());
        for (arg, _) in self.syntax.args.iter().take(self.args.len()) {
            let arg = std::str::from_utf8(arg.unwrap_or_default()).map_err(|_| sql_error::syntax())?;
            if !arg.is_empty() && names.iter().any(|n| n == arg) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    format!("parameter name \"{arg}\" used more than once"),
                )
                .into());
            }
            names.push(arg.to_string());
        }
        Ok(names)
    }

    pub(super) fn bind(
        self,
        compiler: &(impl Compiler + Execution),
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'_>,
        notices: &mut Notices,
    ) -> error::Result<FunctionDefinition> {
        let body = &self.body;
        let args = &self.args;
        let procedure = self.syntax.target == RoutineTarget::Procedure;
        let declared = if procedure {
            Some(Oid::VOID)
        } else {
            binding::declaration::declared_type_oid(resolver, body.result)?
        };
        let handler = body
            .language
            .filter(|_| body.plpgsql)
            .map(|language| compiler.handler(resolver, language))
            .transpose()?;
        let (outputs, bindings) = self.outputs()?;
        if body.window && (!body.internal || procedure || body.returns_set || !outputs.is_empty()) {
            return Err(sql_error::unsupported());
        }
        let variadic = if let Some(index) = body.variadic {
            if index + 1 != args.len() {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "VARIADIC parameter must be the last input parameter",
                )
                .into());
            }
            args[index].oid().variadic_element().ok_or_else(|| {
                Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, "VARIADIC parameter must be an array")
            })?
        } else {
            Oid::INVALID
        };
        let (result, polymorphic) = self.result_type(resolver, declared, &outputs, handler.is_some(), notices)?;
        let defaults = self.defaults(compiler, resolver, name)?;
        let names = self.input_names()?;
        let Self { body, args, config, cost, module, .. } = self;
        let volatility = function_volatility(&body.volatility);
        let input = Body {
            syntax: &body,
            args: &args,
            names: &names,
            result: &result,
            outputs,
            bindings,
            procedure,
            polymorphic,
            volatility,
            has_defaults: !defaults.is_empty(),
            has_settings: !config.is_empty(),
            module,
            handler,
        };
        let CompiledBody { body: compiled, language, source, assertions, notices: body_notices } =
            compiler.compile(resolver, name, input, notices)?;
        if result.is_composite() && resolver.temporary_type_dependency(name.schema, result.oid())? {
            let mut note = sql_error::Notice::new(
                "NOTICE",
                SqlState::SUCCESSFUL_COMPLETION,
                format!(r#"function "{}" will be effectively temporary"#, name.table),
            );
            note.detail =
                Some(format!("It depends on temporary type {}.", resolver.format_type(result.oid(), None)?));
            notices.0.push(note);
        }
        let source = std::str::from_utf8(source).map_err(|_| sql_error::syntax())?.to_owned();
        Ok(FunctionDefinition {
            variadic,
            kind: if procedure {
                ProcedureKind::Procedure
            } else if body.window {
                ProcedureKind::Window
            } else {
                ProcedureKind::Function
            },
            replace: body.replace,
            defaults,
            standard: body.standard,
            atomic: body.atomic,
            language,
            internal: body.internal,
            security_definer: body.security_definer,
            config,
            strict: body.strict,
            assertions,
            leakproof: body.leakproof,
            parallel: body.parallel,
            cost,
            notices: body_notices,
            args,
            names,
            result,
            returns_set: body.returns_set,
            volatility,
            source,
            body: compiled,
        })
    }
}
