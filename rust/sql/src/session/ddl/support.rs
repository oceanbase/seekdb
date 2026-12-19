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

use super::{Ddl, Notices};
use catalog::{Oid, Resolver, SupportDefinition, SupportKind, TableName};
use parser::{SupportCommand, SupportSyntax, TableNameSyntax};
use std::collections::BTreeMap;

fn object(name: TableNameSyntax<'_>) -> error::Result<TableName<'_>> {
    crate::rows::table_name(crate::TableReference {
        schema: name.schema.map(parser::Node::as_text),
        name: name.table.as_text(),
    })
}

fn text_search(
    resolver: Resolver<'_, '_>,
    kind: SupportKind,
    options: Vec<(&[u8], TableNameSyntax<'_>)>,
) -> error::Result<SupportDefinition> {
    let mut fields = BTreeMap::new();
    for (name, target) in options {
        if fields
            .insert(std::str::from_utf8(name)?, object(target)?)
            .is_some()
        {
            return Err(sql_error::syntax());
        }
    }
    let copying = fields.contains_key("copy");
    let mut required = |key: &str| fields.remove(key).ok_or_else(sql_error::syntax);
    let internal = Oid(2281);
    let definition = match kind {
        SupportKind::Parser => SupportDefinition::Parser {
            start: resolver.callback_oid(required("start")?, "2281 23", internal)?,
            token: resolver.callback_oid(required("gettoken")?, "2281 2281 2281", internal)?,
            end: resolver.callback_oid(required("end")?, "2281", Oid(2278))?,
            types: resolver.callback_oid(required("lextypes")?, "2281", internal)?,
        },
        SupportKind::Configuration => SupportDefinition::Configuration {
            parser: if copying {
                resolver.text_config_parser(required("copy")?)?
            } else {
                resolver.support_oid(SupportKind::Parser, required("parser")?)?
            },
        },
        SupportKind::Template => SupportDefinition::Template {
            lexize: resolver.callback_oid(required("lexize")?, "2281 2281 2281 2281", internal)?,
            init: fields
                .remove("init")
                .map(|name| resolver.callback_oid(name, "2281", internal))
                .transpose()?
                .unwrap_or(Oid::INVALID),
        },
        SupportKind::Dictionary => {
            let template = resolver.support_oid(SupportKind::Template, required("template")?)?;
            let mut options = Vec::new();
            for (key, value) in std::mem::take(&mut fields) {
                if !value.schema.is_empty() { return Err(sql_error::syntax()); }
                options.push(format!("{key} = '{}'", value.table.replace('\'', "''")));
            }
            SupportDefinition::Dictionary {
                template,
                options: (!options.is_empty()).then(|| options.join(", ")),
            }
        }
        SupportKind::Conversion => return Err(sql_error::syntax()),
    };
    if !fields.is_empty() {
        return Err(sql_error::unsupported());
    }
    Ok(definition)
}

fn validate_aggregate(
    resolver: Resolver<'_, '_>, options: &[(&[u8], &parser::Node)],
) -> error::Result<()> {
    use sql_error::{Diagnostic, SqlState};
    let option = |key: &[u8]| options.iter().rev().find(|(name, _)| *name == key).map(|(_, value)| *value);
    let required = |key: &[u8], label: &str| option(key).ok_or_else(|| Diagnostic::error(
        SqlState::INVALID_FUNCTION_DEFINITION, format!("aggregate {label} must be specified"),
    ));
    let input = crate::ddl::signature_type(resolver, required(b"basetype", "input type")?)?;
    let transition = required(b"sfunc", "sfunc")?;
    let state = crate::ddl::signature_type(resolver, required(b"stype", "stype")?)?;
    let function = |node: &parser::Node, args: &[sql_types::SqlType]| -> error::Result<(String, Oid)> {
        let name = object(TableNameSyntax::from_relation(node))?;
        let label = if name.schema.is_empty() { name.table.to_owned() } else { format!("{}.{}", name.schema, name.table) };
        let Some(oid) = resolver.typed_function_oid((!name.schema.is_empty()).then_some(name.schema), name.table, args)? else {
            let types = args.iter().map(|t| resolver.format_type(t.oid(), None)).collect::<Result<Vec<_>, _>>()?;
            return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                format!("function {label}({}) does not exist", types.join(", "))).into());
        };
        resolver.require_execute(oid)?;
        Ok((label, resolver.routine_result_and_volatility(oid)?.0))
    };
    let (name, result) = function(transition, &[state.clone(), input])?;
    if result != state.oid() {
        return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!(
            "return type of transition function {name} is not {}", resolver.format_type(state.oid(), None)?,
        )).into());
    }
    if let Some(finalizer) = option(b"finalfunc") {
        function(finalizer, &[state])?;
    }
    Ok(())
}

pub(super) fn execute(
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    syntax: SupportSyntax<'_>,
    path: catalog::SearchPath<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let name = object(syntax.name)?;
    if let SupportCommand::Aggregate(options) = &syntax.command {
        resolver.creation_target(name)?;
        validate_aggregate(resolver, options)?;
        // The executor currently installs built-in aggregate kernels only.
        return Err(sql_error::unsupported());
    }
    if let SupportCommand::Drop { if_exists, .. } = syntax.command {
        if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
            super::missing_object("schema", name.schema, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
            return Ok("DROP");
        }
        let builtin = match syntax.kind {
            b"access method" => Some(("DROP ACCESS METHOD", resolver.access_method_oid(name.table)?)),
            b"language" => Some(("DROP LANGUAGE", resolver.language_oid(name.table)?)),
            b"collation" => Some(("DROP COLLATION", resolver.collation_oid(
                (!name.schema.is_empty()).then_some(name.schema), name.table,
            )?)),
            _ => None,
        };
        if let Some((tag, oid)) = builtin {
            let kind = std::str::from_utf8(syntax.kind)?;
            if oid.is_some() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop {kind} {} because it is required by the database system", name.table)).into());
            }
            super::missing_object(kind, name.table, sql_error::SqlState::UNDEFINED_OBJECT, if_exists, notices)?;
            return Ok(tag);
        }
    }
    let (kind, create, alter, drop) = match syntax.kind {
        b"conversion" => (
            SupportKind::Conversion,
            "CREATE CONVERSION",
            "ALTER CONVERSION",
            "DROP CONVERSION",
        ),
        b"parser" => (
            SupportKind::Parser,
            "CREATE TEXT SEARCH PARSER",
            "ALTER TEXT SEARCH PARSER",
            "DROP TEXT SEARCH PARSER",
        ),
        b"configuration" => (
            SupportKind::Configuration,
            "CREATE TEXT SEARCH CONFIGURATION",
            "ALTER TEXT SEARCH CONFIGURATION",
            "DROP TEXT SEARCH CONFIGURATION",
        ),
        b"template" => (
            SupportKind::Template,
            "CREATE TEXT SEARCH TEMPLATE",
            "ALTER TEXT SEARCH TEMPLATE",
            "DROP TEXT SEARCH TEMPLATE",
        ),
        b"dictionary" => (
            SupportKind::Dictionary,
            "CREATE TEXT SEARCH DICTIONARY",
            "ALTER TEXT SEARCH DICTIONARY",
            "DROP TEXT SEARCH DICTIONARY",
        ),
        _ => return Err(sql_error::syntax()),
    };
    let definition = match syntax.command {
        SupportCommand::Aggregate(_) => unreachable!("aggregate options handled before support objects"),
        SupportCommand::Move(schema) => {
            let oid = resolver.support_oid(kind, name)?;
            ddl.transfer(
                catalog::SchemaObject::Support(kind, oid),
                std::str::from_utf8(schema)?,
            )?;
            return Ok(alter);
        }
        SupportCommand::Drop { cascade, if_exists } => {
            let oid = match resolver.support_oid(kind, name) {
                Ok(oid) => oid,
                Err(catalog::Error::MissingMember(label, object)) if if_exists => {
                    super::missing_object(label, &object, sql_error::SqlState::UNDEFINED_OBJECT, true, notices)?;
                    return Ok(drop);
                }
                Err(error) => return Err(error.into()),
            };
            let behavior = if cascade {
                ddl::DropBehavior::Cascade
            } else {
                ddl::DropBehavior::Restrict
            };
            super::report_dropped(ddl.drop_support(kind, oid, behavior, path)?, notices);
            return Ok(drop);
        }
        SupportCommand::Conversion { from, to, proc } => {
            if !from.eq_ignore_ascii_case(b"latin1") || !to.eq_ignore_ascii_case(b"utf8") {
                return Err(sql_error::unsupported());
            }
            SupportDefinition::Conversion {
                from: 8,
                to: 6,
                procedure: resolver.callback_oid(
                    object(proc)?,
                    "23 23 2275 2281 23 16",
                    Oid(23),
                )?,
            }
        }
        SupportCommand::TextSearch(options) => text_search(resolver, kind, options)?,
    };
    ddl.create_support(resolver.creation_target(name)?, definition)?;
    Ok(create)
}
