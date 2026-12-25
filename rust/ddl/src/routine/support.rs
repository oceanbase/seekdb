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

use crate::Ddl;
use crate::notices::Notices;
use catalog::{Oid, Resolver, SupportKind, TableName};
use parser::{SupportCommand, SupportSyntax, TableNameSyntax};

fn object(name: TableNameSyntax<'_>) -> error::Result<TableName<'_>> {
    binding::declaration::table_name(parser::TableReference {
        schema: name.schema.map(parser::Node::as_text),
        name: name.table.as_text(),
    })
}

mod aggregate;

pub fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    validate_input: impl Fn(String, sql_types::Oid) -> error::Result<()>,
    syntax: SupportSyntax<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let name = object(syntax.name)?;
    if let SupportCommand::RenameAggregate(options, _) | SupportCommand::CommentAggregate(options, _) = &syntax.command {
        use catalog::FunctionChange;
        let types = aggregate::signature(resolver, options)?.inputs.into_iter()
            .map(|ty| resolver.aggregate_type(ty)).collect::<Result<Vec<_>, _>>()?;
        let oid = binding::declaration::RoutineSignature {
            name, args: Some(&types), target: parser::RoutineTarget::Aggregate,
        }.resolve(resolver)?;
        let (tag, change) = match syntax.command {
            SupportCommand::RenameAggregate(_, dest) => (
                "ALTER AGGREGATE",
                FunctionChange::RenameAggregate(std::str::from_utf8(dest)?),
            ),
            SupportCommand::CommentAggregate(_, text) => (
                "COMMENT",
                FunctionChange::CommentAggregate(text.map(std::str::from_utf8).transpose()?),
            ),
            _ => unreachable!(),
        };
        ddl.alter_function(oid, change)?;
        return Ok(tag);
    }
    if let SupportCommand::Aggregate(options, names) = &syntax.command {
        let target = resolver.creation_target(name)?;
        ddl.create_aggregate(target, aggregate::bind(resolver, options, names, validate_input)?)?;
        return Ok("CREATE AGGREGATE");
    }
    if let SupportCommand::Drop { if_exists, .. } = syntax.command {
        if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
            crate::notices::missing_object("schema", name.schema, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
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
            crate::notices::missing_object(kind, name.table, sql_error::SqlState::UNDEFINED_OBJECT, if_exists, notices)?;
            return Ok(tag);
        }
    }
    let (kind, alter, drop) = match syntax.kind {
        b"conversion" => (
            SupportKind::Conversion,
            "ALTER CONVERSION",
            "DROP CONVERSION",
        ),
        b"parser" => (
            SupportKind::Parser,
            "ALTER TEXT SEARCH PARSER",
            "DROP TEXT SEARCH PARSER",
        ),
        b"configuration" => (
            SupportKind::Configuration,
            "ALTER TEXT SEARCH CONFIGURATION",
            "DROP TEXT SEARCH CONFIGURATION",
        ),
        b"template" => (
            SupportKind::Template,
            "ALTER TEXT SEARCH TEMPLATE",
            "DROP TEXT SEARCH TEMPLATE",
        ),
        b"dictionary" => (
            SupportKind::Dictionary,
            "ALTER TEXT SEARCH DICTIONARY",
            "DROP TEXT SEARCH DICTIONARY",
        ),
        _ => return Err(sql_error::syntax()),
    };
    match syntax.command {
        SupportCommand::Aggregate(..) | SupportCommand::RenameAggregate(..) | SupportCommand::CommentAggregate(..) => unreachable!("aggregate options handled before support objects"),
        SupportCommand::Move(schema) => {
            let oid = resolver.support_oid(kind, name)?;
            ddl.transfer(
                catalog::SchemaObject::Support(kind, oid),
                std::str::from_utf8(schema)?,
            )?;
            Ok(alter)
        }
        SupportCommand::Drop { cascade, if_exists } => {
            let oid = match resolver.support_oid(kind, name) {
                Ok(oid) => oid,
                Err(catalog::Error::MissingMember(label, object)) if if_exists => {
                    crate::notices::missing_object(label, &object, sql_error::SqlState::UNDEFINED_OBJECT, true, notices)?;
                    return Ok(drop);
                }
                Err(error) => return Err(error.into()),
            };
            let behavior = if cascade {
                crate::DropBehavior::Cascade
            } else {
                crate::DropBehavior::Restrict
            };
            let dropped = ddl.execute(|catalog| {
                let root = catalog.support_for_drop(kind, oid)?;
                ddl.delete_with_notices(&catalog, &[root], behavior, &mut [], ddl.path)
            })?;
            crate::notices::report_dropped(dropped, notices);
            Ok(drop)
        }
        SupportCommand::UnsupportedCreate => Err(sql_error::unsupported()),
    }
}
