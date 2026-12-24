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

use binding::declaration::object_name;
use crate::routine;
use crate::types::type_drop;
use crate::Ddl;
use crate::notices::Notices;
use catalog::{Oid, Resolver, TableName};
use crate::DropBehavior;
use sql_types::postgres::routines::CastMethod;
use parser::{CastAction, CastSyntax, Node};
use sql_error::{Diagnostic, SqlState};

fn endpoint(
    resolver: Resolver<'_, '_>,
    node: &Node,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<Option<Oid>> {
    if let Some((schema, name)) = parser::expression::declared_type_name(node) {
        let name = TableName {
            schema: schema.unwrap_or_default(),
            table: name,
        };
        return type_drop::lookup(resolver, name, if_exists, notices);
    }
    Ok(Some(binding::declaration::signature_type(resolver, node)?.oid()))
}

pub fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    syntax: CastSyntax<'_>,
    behavior: DropBehavior,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let if_exists = matches!(syntax.action, CastAction::Drop { if_exists: true });
    let Some(source) = endpoint(resolver, syntax.source, if_exists, notices)? else {
        return Ok("DROP CAST");
    };
    let Some(target) = endpoint(resolver, syntax.target, if_exists, notices)? else {
        return Ok("DROP CAST");
    };
    match syntax.action {
        CastAction::WithoutRoutine { binary, context } => {
            let method = if binary { CastMethod::Binary } else { CastMethod::InputOutput };
            ddl.create_cast(source, target, Oid::INVALID, context, method)?;
            Ok("CREATE CAST")
        }
        CastAction::Create {
            function,
            signature,
            context,
        } => {
            let args = signature
                .unwrap_or_default()
                .iter()
                .map(|node| binding::declaration::signature_type(resolver, node))
                .collect::<error::Result<Vec<_>>>()?;
            let function = routine::resolve_function(
                resolver,
                object_name(&function)?,
                &args,
                sql_types::postgres::routines::RoutineTarget::Function,
                signature.is_none(),
                false,
                notices,
            )?
            .ok_or_else(sql_error::unsupported)?;
            ddl.create_cast(source, target, function, context, CastMethod::Function)?;
            for (oid, side) in [(source, "source"), (target, "target")] {
                if resolver.is_domain(oid)? {
                    notices.warning(SqlState::WARNING, format!(
                        "cast will be ignored because the {side} data type is a domain"));
                    break;
                }
            }
            Ok("CREATE CAST")
        }
        CastAction::Drop { if_exists } => {
            if let Some(oid) = resolver.cast_oid(source, target)? {
                ddl.drop_cast(oid, behavior)?;
            } else {
                let label = |node: &Node, oid: Oid| {
                    if if_exists {
                        return type_drop::signature_label(resolver, node, oid);
                    }
                    resolver.format_type(oid, None)
                };
                let message = format!(
                    "cast from type {} to type {} does not exist",
                    label(syntax.source, source)?,
                    label(syntax.target, target)?
                );
                if !if_exists {
                    return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT, message).into());
                }
                notices.push((
                    SqlState::SUCCESSFUL_COMPLETION,
                    format!("{message}, skipping"),
                ));
            }
            Ok("DROP CAST")
        }
    }
}
