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

use super::{signature_type, Notices};
use catalog::{Oid, Resolver};
use parser::{FunctionSyntax, RoutineTarget, SqlBodySyntax};
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;

fn argument_type(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    allow_polymorphic: bool,
) -> error::Result<SqlType> {
    if allow_polymorphic {
        if let Some(oid) =
            crate::ddl::declared_type_oid(resolver, node)?.filter(|oid| oid.family().is_some())
        {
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
    let name = catalog::TableName {
        schema: schema.unwrap_or_default(),
        table,
    };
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
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_TABLE,
            format!(r#"relation "{label}" does not exist"#),
        )
        .into());
    };
    let row_type = resolver
        .type_oid(Some(relation.name().schema), table)?
        .ok_or_else(sql_error::unsupported)?;
    let Some((_, ty)) = resolver
        .composite_fields(row_type)?
        .into_iter()
        .find(|(name, _)| name == field)
    else {
        let error = Diagnostic::error(
            SqlState::UNDEFINED_COLUMN,
            format!(r#"column "{field}" of relation "{table}" does not exist"#),
        );
        return Err(if parameter {
            error.at_offset(node.span().start).into()
        } else {
            error.into()
        });
    };
    let oid = ty.oid();
    notices.push((
        SqlState::SUCCESSFUL_COMPLETION,
        format!(
            "type reference {label}.{field}%TYPE converted to {}",
            resolver.format_type(oid, None)?
        ),
    ));
    match oid.as_builtin() {
        Some(builtin) if !builtin.pseudo() => Ok(Some(builtin.sql_type())),
        None if ty.is_composite() => Ok(Some(ty)),
        _ => Err(sql_error::unsupported()),
    }
}

pub(super) struct Parameters {
    pub args: Vec<SqlType>,
    pub output_types: Vec<Oid>,
}

pub(super) fn parameters(
    resolver: Resolver<'_, '_>,
    syntax: &FunctionSyntax<'_>,
    notices: &mut Notices,
) -> error::Result<Option<Parameters>> {
    let mut args = Vec::with_capacity(syntax.args.len());
    let mut output_types = Vec::new();
    let sql_body = syntax
        .body
        .as_ref()
        .filter(|body| !body.language_c && !body.internal && !body.plpgsql);
    let allow_polymorphic = syntax.body.as_ref().is_none_or(|body| body.plpgsql);
    for (node, input, output) in syntax.parameter_types() {
        // An internal function can name a shell before CREATE TYPE
        // supplies its storage. Only a known implementation can supply
        // the missing physical representation during body analysis.
        if syntax.args.len() == 1
            && syntax.body.as_ref().is_some_and(|body| {
                body.internal && body.source == b"hashint4" && !body.returns_set
            })
        {
            if let Some(id) = crate::ddl::declared_type_oid(resolver, node)? {
                if let Some(row) = resolver
                    .type_definition(id)?
                    .filter(|r| r.is_base_definition() && r.typisdefined == 0)
                {
                    let mut notice = crate::session::Notice::new(
                        "NOTICE",
                        SqlState::SUCCESSFUL_COMPLETION,
                        format!("argument type {} is only a shell", row.typname),
                    );
                    notice.position = Some(node.span().start + 1);
                    notices.0.push(notice);
                    args.push(
                        sql_types::SqlType::domain(id, Oid::INT4.sql_type())
                            .ok_or_else(sql_error::unsupported)?,
                    );
                    continue;
                }
            }
        }
        if syntax.if_exists && !super::super::type_drop::signature_exists(resolver, node, notices)?
        {
            return Ok(None);
        }
        let ty = if syntax.target == RoutineTarget::Aggregate && syntax.body.is_none() {
            crate::ddl::identity_type(resolver, node)?
        } else if let Some(ty) = referenced_column_type(resolver, node, true, notices)? {
            ty
        } else if let Some(body) = sql_body {
            match crate::ddl::declared_type_oid(resolver, node)? {
                Some(oid) if oid.family().is_some() => {
                    if body.standard {
                        return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                        "SQL function with unquoted function body cannot have polymorphic arguments").into());
                    }
                    oid.sql_type()
                }
                Some(oid @ (Oid::RECORD | Oid::RECORD_ARRAY)) if output && !input => oid.sql_type(),
                Some(oid) if oid.pseudo() => {
                    let label = if oid == Oid::ANY {
                        r#""any""#
                    } else {
                        oid.display_name()
                    };
                    return Err(Diagnostic::error(
                        SqlState::INVALID_FUNCTION_DEFINITION,
                        format!("SQL functions cannot have arguments of type {label}"),
                    )
                    .into());
                }
                _ => argument_type(resolver, node, false)?,
            }
        } else {
            argument_type(resolver, node, allow_polymorphic)?
        };
        if output {
            output_types.push(ty.oid());
        }
        if input {
            args.push(ty);
        }
    }

    validate_procedure(syntax)?;
    Ok(Some(Parameters { args, output_types }))
}

fn validate_procedure(syntax: &FunctionSyntax<'_>) -> error::Result<()> {
    if let Some(body) = syntax
        .body
        .as_ref()
        .filter(|_| syntax.target == RoutineTarget::Procedure)
    {
        let mut inputs = 0;
        for (position, (_, input, _)) in syntax.parameter_types().enumerate() {
            if body.variadic.is_some_and(|index| index < inputs) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "VARIADIC parameter must be the last parameter",
                )
                .at_offset(syntax.parameter_offset(position))
                .into());
            }
            if !input && body.defaults[..inputs].iter().any(Option::is_some) {
                return Err(Diagnostic::error(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "procedure OUT parameters cannot appear after one with a default value",
                )
                .at_offset(syntax.parameter_offset(position))
                .into());
            }
            inputs += usize::from(input);
        }
    }

    Ok(())
}

pub(super) struct Returns {
    pub outputs: Vec<(String, Oid)>,
    pub bindings: Vec<query::PlOutput>,
    pub output_parameters: Vec<(query::PlOutput, String, Oid)>,
    pub variadic: Oid,
    pub polymorphic_sql: bool,
    pub polymorphic_block: bool,
    pub result: SqlType,
}

pub(super) fn returns(
    resolver: Resolver<'_, '_>,
    syntax: &FunctionSyntax<'_>,
    body: &SqlBodySyntax<'_>,
    parameters: &Parameters,
    declared: Option<Oid>,
    procedural: bool,
    notices: &mut Notices,
) -> error::Result<Returns> {
    let procedure = syntax.target == RoutineTarget::Procedure;
    let args = &parameters.args;
    let output_types = parameters.output_types.iter().copied();
    let mut outputs = Vec::new();
    let mut bindings = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for ((&(name, _), &(position, inout)), ty) in body
        .outputs
        .iter()
        .zip(&body.output_bindings)
        .zip(output_types)
    {
        bindings.push(query::PlOutput { position, inout });
        if !name.is_empty()
            && (!used.insert(name)
                || (!inout && syntax.args.iter().any(|(arg, _)| *arg == Some(name))))
        {
            return Err(Diagnostic::error(
                SqlState::INVALID_FUNCTION_DEFINITION,
                format!(
                    "parameter name \"{}\" used more than once",
                    std::str::from_utf8(name)?
                ),
            )
            .into());
        }
        outputs.push((std::str::from_utf8(name)?.to_string(), ty));
    }
    let output_parameters = bindings
        .iter()
        .cloned()
        .zip(&outputs)
        .map(|(binding, (name, oid))| (binding, name.clone(), *oid))
        .collect();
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
            Diagnostic::error(
                SqlState::INVALID_FUNCTION_DEFINITION,
                "VARIADIC parameter must be an array",
            )
        })?
    } else {
        Oid::INVALID
    };
    let array_signature = args
        .iter()
        .any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY));
    let polymorphic_sql = args.iter().any(|ty| ty.oid().family().is_some())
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
    let implicit_output = matches!(body.outputs.as_slice(), [(_, node)] if node.span().start == body.result.span().start);
    let reference = if implicit_output {
        None
    } else {
        referenced_column_type(resolver, body.result, false, notices)?
    };
    if !procedure && !procedural && !body.returns_set && outputs.len() == 1 {
        let (_, ty) = outputs.pop().ok_or_else(sql_error::invalid_row)?;
        if declared != Some(ty) {
            return Err(Diagnostic::error(
                SqlState::INVALID_FUNCTION_DEFINITION,
                format!(
                    "function result type must be {} because of OUT parameters",
                    resolver.format_type(ty, None)?
                ),
            )
            .into());
        }
    }
    if !procedure && !procedural && outputs.len() > 1 && declared != Some(Oid::RECORD) {
        return Err(Diagnostic::error(
            SqlState::INVALID_FUNCTION_DEFINITION,
            "function result type must be record because of OUT parameters",
        )
        .into());
    }
    let result = match declared {
        Some(oid)
            if body.returns_set && outputs.len() == 1 && outputs[0].1 == oid && !body.plpgsql =>
        {
            oid.sql_type()
        }
        _ if procedure && !outputs.is_empty() => Oid::RECORD.sql_type(),
        _ if !procedure
            && procedural
            && (implicit_output || body.result.kind() == parser::NodeKind::Missing) =>
        {
            match outputs.as_slice() {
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
            let required = match outputs.as_slice() {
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
        Some(
            oid @ (Oid::ANYELEMENT | Oid::ANYARRAY | Oid::ANYCOMPATIBLE | Oid::ANYCOMPATIBLEARRAY),
        ) if (polymorphic_sql || polymorphic_block) && outputs.is_empty() => oid.sql_type(),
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
        Some(Oid::VOID) if !body.language_c && !body.internal && outputs.is_empty() => {
            Oid::VOID.sql_type()
        }
        Some(Oid::RECORD) if !body.language_c && !body.internal && outputs.len() != 1 => {
            Oid::RECORD.sql_type()
        }
        _ if !outputs.is_empty() => return Err(sql_error::unsupported()),
        _ => {
            let mut output = binding::ddl::bind_column_type(1, b"result", body.result, true, true)
                .map_err(crate::ddl::column_error)?;
            crate::ddl::resolve_column_type(resolver, body.result, &mut output)?;
            let result = output.sql_type.ok_or_else(sql_error::unsupported)?;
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
    if procedural || (!body.language_c && !body.internal) {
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

    Ok(Returns {
        outputs,
        bindings,
        output_parameters,
        variadic,
        polymorphic_sql,
        polymorphic_block,
        result,
    })
}
