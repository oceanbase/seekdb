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
            parser: resolver.support_oid(SupportKind::Parser, required("parser")?)?,
        },
        SupportKind::Template => SupportDefinition::Template {
            lexize: resolver.callback_oid(required("lexize")?, "2281 2281 2281 2281", internal)?,
            init: fields
                .remove("init")
                .map(|name| resolver.callback_oid(name, "2281", internal))
                .transpose()?
                .unwrap_or(Oid::INVALID),
        },
        SupportKind::Dictionary => SupportDefinition::Dictionary {
            template: resolver.support_oid(SupportKind::Template, required("template")?)?,
        },
        SupportKind::Conversion => return Err(sql_error::syntax()),
    };
    if !fields.is_empty() {
        return Err(sql_error::unsupported());
    }
    Ok(definition)
}

pub(super) fn execute(
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    syntax: SupportSyntax<'_>,
    path: catalog::SearchPath<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let name = object(syntax.name)?;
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
        SupportCommand::Move(schema) => {
            let oid = resolver.support_oid(kind, name)?;
            ddl.transfer(
                catalog::SchemaObject::Support(kind, oid),
                std::str::from_utf8(schema)?,
            )?;
            return Ok(alter);
        }
        SupportCommand::Drop { cascade } => {
            let oid = resolver.support_oid(kind, name)?;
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
