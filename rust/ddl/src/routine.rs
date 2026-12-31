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

mod change;
mod definition;
mod signature;
mod storage;
pub(crate) mod support;
pub(crate) mod trigger;

use crate::notices::Notices;
use crate::Ddl;
use binding::declaration::{signature_type, table_name, RoutineSignature};
use catalog::{Oid, Resolver};
pub use definition::{Body, CompiledBody};
use parser::RoutineTarget;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::Volatility;

pub(crate) fn grant_function(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    kind: RoutineTarget,
) -> error::Result<catalog::Oid> {
    let name = binding::declaration::object_name(&reference.name)?;
    let args = reference.args.map(|nodes| {
        nodes.into_iter().map(|node| signature_type(resolver, node)).collect::<error::Result<Vec<_>>>()
    }).transpose()?;
    RoutineSignature { name, target: kind, args: args.as_deref() }.resolve_grant(resolver)
}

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

struct Definition<'a> {
    syntax: parser::FunctionSyntax<'a>,
    body: parser::SqlBodySyntax<'a>,
    parameters: signature::Parameters,
    config: Vec<String>,
    cost: f32,
    module: Option<&'a str>,
}

pub trait Compiler {
    type Handler;
    type Validation;

    fn invalidate(&self, oid: Oid);
    fn validate_created(&self, name: &str, source: &[u8], validation: Self::Validation) -> error::Result<()>;
    fn handler(&self, resolver: Resolver<'_, '_>, name: &[u8]) -> error::Result<Self::Handler>;
    fn settings(&self, nodes: &[parser::Node]) -> error::Result<Vec<String>>;
    fn setting(&self, node: &parser::Node) -> error::Result<(&'static str, Option<String>)>;
    fn compile<'a>(
        &self,
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'a>,
        input: Body<'a, Self::Handler>,
        notices: &mut Notices,
    ) -> error::Result<CompiledBody<'a, Self::Validation>>;
}

pub(crate) fn commands(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    compiler: &(impl Compiler + crate::host::Execution),
    functions: Vec<parser::FunctionSyntax<'_>>,
    behavior: crate::DropBehavior,
    notices: &mut Notices,
    superuser: bool,
) -> error::Result<&'static str> {
    let mut tag = None;
    for syntax in functions {
        tag = Some(ddl.resolve(|resolver| {
            execute(ddl, compiler, resolver, syntax, behavior, notices, None, superuser)
        })?);
    }
    tag.ok_or_else(sql_error::syntax)
}

fn unsupported_c_function(superuser: bool) -> error::Error {
    if superuser {
        sql_error::unsupported()
    } else {
        Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied for language c").into()
    }
}

pub(crate) fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    compiler: &(impl Compiler + crate::host::Execution),
    resolver: Resolver<'_, '_>,
    mut syntax: parser::FunctionSyntax<'_>,
    behavior: crate::DropBehavior,
    notices: &mut Notices,
    installation: Option<&crate::extension::Installation<'_>>,
    superuser: bool,
) -> error::Result<&'static str> {
    let name = table_name(parser::TableReference {
        schema: installation.map(|i| i.schema.as_bytes()).or_else(|| syntax.name.schema.map(parser::Node::as_text)),
        name: syntax.name.table.as_text(),
    })?;
    let drop_tag = change::drop_tag(syntax.target);
    if syntax.if_exists && !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
        crate::notices::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
        return Ok(drop_tag);
    }
    let config = match &syntax.body {
        Some(body) => {
            if let Some(message) = body.definition_error {
                return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, message).into());
            }
            if body.language == Some(b"c") {
                // Only managed packages implement our C ABI. Reject arbitrary
                // libraries before resolving types or creating shell objects.
                let managed = body.source.starts_with(b"$libdir/")
                    || (body.source == b"MODULE_PATHNAME" && installation.is_some());
                if !superuser || !managed {
                    return Err(unsupported_c_function(superuser));
                }
            }
            change::validate_attributes(syntax.invalid_attribute)?;
            let config = compiler.settings(body.settings)?;
            if !config.is_empty()
                && (body.standard || body.internal || syntax.target != RoutineTarget::Function)
            {
                return Err(sql_error::unsupported());
            }
            config
        }
        None => Vec::new(),
    };
    if let Some(body) = syntax.body.as_ref().filter(|body| {
        body.internal
            && body.strict
            && !body.returns_set
            && !body.replace
            && matches!(body.volatility, parser::FunctionVolatility::Immutable)
            && matches!(body.source, b"textin" | b"textout" | b"int4in" | b"int4out" | b"int8in" | b"int8out")
    }) {
        let [(_, arg)] = syntax.args.as_slice() else { return Err(sql_error::unsupported()) };
        let input = binding::declaration::declared_type_oid(resolver, arg)?.ok_or_else(sql_error::unsupported)?;
        let result =
            binding::declaration::declared_type_oid(resolver, body.result)?.ok_or_else(sql_error::unsupported)?;
        ddl.create_io_function(
            resolver.creation_target(name)?,
            input,
            result,
            std::str::from_utf8(body.source)?,
        )?;
        for (id, kind, position) in [(input, "argument", Some(arg.span().start + 1)), (result, "return", None)] {
            if let Some(row) = resolver.type_definition(id)?.filter(|row| row.typisdefined == 0) {
                let mut notice = sql_error::Notice::new(
                    "NOTICE",
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("{kind} type {} is only a shell", row.typname),
                );
                notice.position = position;
                notices.0.push(notice);
            }
        }
        return Ok("CREATE FUNCTION");
    }
    let Some(parameters) = signature::parameters(resolver, &syntax, notices)? else {
        return Ok(drop_tag);
    };
    let Some(body) = syntax.body.take() else {
        let Some(oid) = change::existing_oid(resolver, name, &syntax, &parameters.args, notices)? else {
            return Ok(drop_tag);
        };
        return change::apply(compiler, ddl, resolver, oid, syntax, behavior, notices);
    };
    let name = resolver.creation_target(name)?;
    if body.leakproof && !superuser {
        return Err(Diagnostic::error(
            SqlState::INSUFFICIENT_PRIVILEGE,
            "only superuser can define a leakproof function",
        )
        .into());
    }
    let cost = match body.cost {
        Some(text) => function_cost(text)?,
        None if body.internal || body.language == Some(b"c") => 1.0,
        None => 100.0,
    };
    let procedure = syntax.target == RoutineTarget::Procedure;
    Definition {
        syntax, body, parameters, config, cost, module: installation.and_then(|i| i.module),
    }.install(ddl, compiler, resolver, name, notices, installation.map(|i| i.oid))?;
    Ok(if procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" })
}
