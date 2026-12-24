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

mod storage;
pub(crate) mod trigger;
pub(crate) mod support;

use crate::types::signature_type;
use crate::notices::Notices;
use catalog::Resolver;
use parser::RoutineTarget;
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;

pub fn resolve_function(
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

pub(crate) fn resolve_routine(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    args: &[SqlType],
    omitted_signature: bool,
    if_exists: bool,
    notices: &mut Notices,
    target: RoutineTarget,
    nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let Some(oid) = lookup_routine(resolver, name, args, omitted_signature, if_exists, notices, target, nodes)?
    else {
        return Ok(None);
    };
    if !target.accepts(resolver.routine_kind(oid)?) {
        let qualified =
            if name.schema.is_empty() { name.table.to_owned() } else { format!("{}.{}", name.schema, name.table) };
        let types =
            args.iter().map(|t| resolver.format_type(t.oid(), None)).collect::<Result<Vec<_>, _>>()?.join(", ");
        return Err(Diagnostic::error(
            SqlState::WRONG_OBJECT_TYPE,
            format!("{qualified}({types}) is not a {}", target.label()),
        )
        .into());
    }
    Ok(Some(oid))
}

fn lookup_routine(
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    args: &[SqlType],
    omitted_signature: bool,
    if_exists: bool,
    notices: &mut Notices,
    target: RoutineTarget,
    nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let kind = target.label();
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let types =
        args.iter().map(|t| resolver.format_type(t.oid(), None)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let qualified = schema.map_or_else(|| name.table.to_owned(), |ns| format!("{ns}.{}", name.table));
    let signature = if target == RoutineTarget::Aggregate && args.is_empty() { "*" } else { &types };
    let label = format!("{kind} {qualified}({signature})");
    let oid = if omitted_signature {
        match resolver.procedure_oids(schema, name.table)?.as_slice() {
            [] => None,
            [oid] => Some(*oid),
            _ => {
                let mut report = Diagnostic::error(
                    SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"{kind} name "{qualified}" is not unique"#),
                );
                report.hint = Some(format!("Specify the argument list to select the {kind} unambiguously."));
                return Err(report.into());
            }
        }
    } else {
        resolver.typed_function_oid(schema, name.table, args)?
    };
    let Some(oid) = oid else {
        if if_exists {
            let types = nodes
                .iter()
                .zip(args)
                .map(|((_, node), ty)| crate::types::type_drop::signature_label(resolver, node, ty.oid()))
                .collect::<Result<Vec<_>, _>>()?
                .join(",");
            let label = format!("{kind} {qualified}({types})");
            notices.push((SqlState::SUCCESSFUL_COMPLETION, format!("{label} does not exist, skipping")));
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

pub fn check_routine_kind(
    resolver: Resolver<'_, '_>,
    oid: catalog::Oid,
    kind: RoutineTarget,
    grant: bool,
) -> error::Result<()> {
    let actual = resolver.routine_kind(oid)?;
    let matches = if grant { kind.grants(actual) } else { kind.accepts(actual) };
    if !matches {
        let kind = kind.label();
        let name = resolver.object_name(catalog::Oid::REGPROCEDURE, oid)?;
        let article = if kind == "aggregate" { "an" } else { "a" };
        return Err(
            Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is not {article} {kind}")).into()
        );
    }
    Ok(())
}

pub(crate) fn function_reference(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    grant_function(resolver, reference, RoutineTarget::Function, notices)
}

pub(crate) fn grant_function(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    kind: RoutineTarget,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    let name = crate::opclass::object_name(&reference.name)?;
    let omitted = reference.args.is_none();
    let args = reference
        .args
        .unwrap_or_default()
        .into_iter()
        .map(|node| signature_type(resolver, node))
        .collect::<error::Result<Vec<_>>>()?;
    let oid = lookup_routine(resolver, name, &args, omitted, false, notices, kind, &[])?
        .ok_or_else(sql_error::unsupported)?;
    check_routine_kind(resolver, oid, kind, true)?;
    Ok(oid)
}

use crate::command::table_name;
use crate::Ddl;
use catalog::Oid;
use sql_types::postgres::routines::Volatility;

pub fn argument_type(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    allow_polymorphic: bool,
) -> error::Result<SqlType> {
    if allow_polymorphic {
        if let Some(oid) = crate::types::declared_type_oid(resolver, node)?.filter(|oid| oid.family().is_some())
        {
            return Ok(oid.sql_type());
        }
    }
    signature_type(resolver, node)
}

pub fn referenced_column_type(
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

fn function_volatility(value: &parser::FunctionVolatility) -> Volatility {
    match value {
        parser::FunctionVolatility::Immutable => Volatility::Immutable,
        parser::FunctionVolatility::Stable => Volatility::Stable,
        parser::FunctionVolatility::Volatile => Volatility::Volatile,
    }
}

pub(crate) fn complete_fixed_type(
    runtime: &impl crate::host::Routines,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    name: catalog::TableName<'_>,
    options: &[parser::Node],
) -> error::Result<()> {
    let mut args = std::collections::BTreeMap::new();
    for option in options {
        let (key, value) = option.storage_parameter().ok_or_else(sql_error::syntax)?;
        let key = std::str::from_utf8(key)?;
        if !matches!(key, "input" | "output" | "internallength" | "alignment" | "typmod_in" | "typmod_out") {
            return Err(sql_error::unsupported());
        }
        let value = std::str::from_utf8(value.ok_or_else(sql_error::syntax)?)?;
        if args.insert(key, value).is_some() {
            return Err(sql_error::syntax());
        }
    }
    let required = |key: &str| args.get(key).copied().ok_or_else(sql_error::unsupported);
    let size =
        required("internallength")?.parse::<i16>().ok().filter(|n| *n > 0).ok_or_else(sql_error::unsupported)?;
    let alignment = match args.get("alignment").copied().unwrap_or("int4") {
        "char" => 'c',
        "int2" => 's',
        "int4" => 'i',
        "double" => 'd',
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
        if io.input != (key == "input") {
            return Err(sql_error::unsupported());
        }
        runtime.validate_io(&io)?;
        Ok(proc)
    };
    let input = function("input", Oid::CSTRING)?;
    let output = function("output", id)?;
    ddl.complete_base_type(id, input, output, catalog::BaseLayout::Fixed { size, alignment, modifiers })
}

pub struct Definition<'a> {
    pub syntax: parser::FunctionSyntax<'a>,
    pub body: parser::SqlBodySyntax<'a>,
    pub args: Vec<SqlType>,
    pub output_types: Vec<Oid>,
    pub config: Vec<String>,
    pub cost: f32,
    pub module: Option<&'a str>,
}

pub trait Compiler {
    fn settings(&self, nodes: &[parser::Node]) -> error::Result<Vec<String>>;
    fn setting(&self, node: &parser::Node) -> error::Result<(&'static str, Option<String>)>;
    fn compile(
        &self,
        resolver: Resolver<'_, '_>,
        name: catalog::TableName<'_>,
        definition: Definition<'_>,
        notices: &mut Notices,
    ) -> error::Result<catalog::FunctionDefinition>;
}

pub(crate) fn commands(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    compiler: &impl Compiler,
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

pub(crate) fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    compiler: &impl Compiler,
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
    let drop_tag = match syntax.target {
        RoutineTarget::Function => "DROP FUNCTION",
        RoutineTarget::Procedure => "DROP PROCEDURE",
        RoutineTarget::Aggregate => "DROP AGGREGATE",
        RoutineTarget::Routine => "DROP ROUTINE",
    };
    if syntax.if_exists && !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
        crate::notices::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
        return Ok(drop_tag);
    }
    let config = match &syntax.body {
        Some(body) => {
            let config = compiler.settings(body.settings)?;
            if !config.is_empty()
                && (body.standard || body.internal || body.language_c || syntax.target != RoutineTarget::Function)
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
        if body.language_c
            && body.strict
            && !body.returns_set
            && !body.replace
            && matches!(body.volatility, parser::FunctionVolatility::Immutable)
        {
            let input = parser::expression::declared_type_name(arg);
            let output = parser::expression::declared_type_name(body.result);
            let is_cstring =
                |name: Option<(Option<&str>, &str)>| matches!(name, Some((None | Some("pg_catalog"), "cstring")));
            if is_cstring(input) || is_cstring(output) {
                let incoming = is_cstring(input);
                let target = if incoming { body.result } else { *arg };
                let (schema, label) =
                    parser::expression::declared_type_name(target).ok_or_else(sql_error::unsupported)?;
                if target.collection_children().is_some()
                    || parser::expression::type_syntax(target).argument_count != 0
                {
                    return Err(sql_error::unsupported());
                }
                let custom = match resolver.type_oid(schema, label)? {
                    Some(id) => {
                        if resolver.type_definition(id)?.is_some_and(|row| row.typisdefined == 0) {
                            let kind = if incoming { "return" } else { "argument" };
                            let mut notice = sql_error::Notice::new(
                                "NOTICE",
                                SqlState::SUCCESSFUL_COMPLETION,
                                format!("{kind} type {label} is only a shell"),
                            );
                            if !incoming {
                                notice.position = Some(arg.span().start + 1);
                            }
                            notices.0.push(notice);
                        }
                        id
                    }
                    None if incoming => {
                        let dest = resolver
                            .creation_target(catalog::TableName { schema: schema.unwrap_or(""), table: label })?;
                        let id = ddl.create_shell(dest)?;
                        let mut notice = sql_error::Notice::new(
                            "NOTICE",
                            SqlState::SUCCESSFUL_COMPLETION,
                            format!(r#"type "{label}" is not yet defined"#),
                        );
                        notice.detail = Some("Creating a shell type definition.".into());
                        notices.0.push(notice);
                        id
                    }
                    None => return Err(sql_error::unsupported()),
                };
                let (arg, result) = if incoming { (Oid::CSTRING, custom) } else { (custom, Oid::CSTRING) };
                let symbol = std::str::from_utf8(body.symbol.unwrap_or(syntax.name.table.as_text()))?;
                ddl.create_io_function(
                    resolver.creation_target(name)?,
                    arg,
                    result,
                    symbol,
                    Some(std::str::from_utf8(body.source)?),
                )?;
                return Ok("CREATE FUNCTION");
            }
        }
    }
    if let Some(body) = syntax.body.as_ref().filter(|body| {
        body.internal
            && body.strict
            && !body.returns_set
            && !body.replace
            && matches!(body.volatility, parser::FunctionVolatility::Immutable)
            && matches!(body.source, b"textin" | b"textout" | b"int4in" | b"int4out" | b"int8in" | b"int8out")
    }) {
        let [(_, arg)] = syntax.args.as_slice() else { return Err(sql_error::unsupported()) };
        let input = crate::types::declared_type_oid(resolver, arg)?.ok_or_else(sql_error::unsupported)?;
        let result =
            crate::types::declared_type_oid(resolver, body.result)?.ok_or_else(sql_error::unsupported)?;
        ddl.create_io_function(
            resolver.creation_target(name)?,
            input,
            result,
            std::str::from_utf8(body.source)?,
            None,
        )?;
        for (id, kind, position) in [(input, "argument", Some(arg.span().start + 1)), (result, "return", None)] {
            if let Some(row) = resolver.type_definition(id)?.filter(|row| row.typisdefined == 0) {
                let mut notice = sql_error::Notice::new(
                    "NOTICE",
                    SqlState::SUCCESSFUL_COMPLETION,
                    format!("{kind} type {} is only a shell", row.typname),
                );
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
        if syntax.args.len() == 1
            && syntax
                .body
                .as_ref()
                .is_some_and(|body| body.internal && body.source == b"hashint4" && !body.returns_set)
        {
            if let Some(id) = crate::types::declared_type_oid(resolver, node)? {
                if let Some(row) =
                    resolver.type_definition(id)?.filter(|r| r.is_base_definition() && r.typisdefined == 0)
                {
                    let mut notice = sql_error::Notice::new(
                        "NOTICE",
                        SqlState::SUCCESSFUL_COMPLETION,
                        format!("argument type {} is only a shell", row.typname),
                    );
                    notice.position = Some(node.span().start + 1);
                    notices.0.push(notice);
                    args.push(
                        sql_types::SqlType::domain(id, Oid::INT4.sql_type()).ok_or_else(sql_error::unsupported)?,
                    );
                    continue;
                }
            }
        }
        if syntax.if_exists && !crate::types::type_drop::signature_exists(resolver, node, notices)? {
            return Ok(drop_tag);
        }
        let ty = if syntax.target == RoutineTarget::Aggregate && syntax.body.is_none() {
            crate::types::identity_type(resolver, node)?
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
    let Some(body) = syntax.body.take() else {
        let Some(oid) = resolve_routine(
            resolver,
            name,
            &args,
            syntax.omitted_signature,
            syntax.if_exists,
            notices,
            syntax.target,
            &syntax.args,
        )?
        else {
            return Ok(drop_tag);
        };
        if let Some(alter) = syntax.alter {
            use catalog::FunctionChange;
            use parser::FunctionAlter;
            match alter {
                FunctionAlter::Rename(name) => ddl.alter_function(oid, FunctionChange::RenameFunction(name))?,
                FunctionAlter::Setting(action) => {
                    let change = if action.kind() == parser::NodeKind::ResetParameter
                        && action.as_text().eq_ignore_ascii_case(b"all")
                    {
                        FunctionChange::ResetSettings
                    } else {
                        let (name, value) = compiler.setting(action)?;
                        FunctionChange::Setting { name, value }
                    };
                    ddl.alter_function(oid, change)?;
                }
                FunctionAlter::SetSchema(schema) => {
                    ddl.transfer(catalog::SchemaObject::Procedure(oid), std::str::from_utf8(schema)?)?
                }
                FunctionAlter::Volatility(value) => {
                    ddl.alter_function(oid, FunctionChange::Volatility(function_volatility(&value)))?
                }
                FunctionAlter::Strict(strict) => ddl.alter_function(oid, FunctionChange::Strict(strict))?,
                FunctionAlter::Owner(name) => {
                    ddl.alter_function(oid, FunctionChange::Owner(std::str::from_utf8(name)?))?
                }
                FunctionAlter::Security(definer) => ddl.alter_function(oid, FunctionChange::Security(definer))?,
            }
            return Ok("ALTER FUNCTION");
        }
        let label = format!("function {}", resolver.object_name(catalog::Oid::REGPROCEDURE, oid)?);
        let objects = resolver.function_dependents(oid)?;
        crate::notices::report_drop(ddl.drop_function(oid, behavior), behavior, label, objects, notices)?;
        return Ok(drop_tag);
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
        Some(text) => std::str::from_utf8(text)?
            .parse::<f32>()
            .ok()
            .filter(|cost| cost.is_finite() && *cost > 0.0)
            .ok_or_else(|| Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "COST must be positive"))?,
        None if body.internal || body.language_c => 1.0,
        None => 100.0,
    };
    let procedure = syntax.target == RoutineTarget::Procedure;
    let definition = compiler.compile(
        resolver,
        name,
        Definition { syntax, body, args, output_types, config, cost, module: installation.and_then(|i| i.module) },
        notices,
    )?;
    ddl.create_function(name, definition, installation.map(|i| i.oid))?;
    Ok(if procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" })
}
