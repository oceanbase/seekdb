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

use crate::types::signature_type;
use crate::command::table_name;
use crate::Ddl;
use crate::notices::Notices;
use catalog::{Oid, OperatorClassDefinition, Resolver, TableName};
use crate::DropBehavior;
use parser::{MemberObject, OperatorClassAction, OperatorClassSyntax, TableNameSyntax};
use sql_error::{Diagnostic, SqlState};

pub fn object_name<'a>(syntax: &TableNameSyntax<'a>) -> error::Result<TableName<'a>> {
    table_name(parser::TableReference {
        name: syntax.table.as_text(),
        schema: syntax.schema.map(parser::Node::as_text),
    })
}

pub fn resolve_class(
    resolver: Resolver<'_, '_>,
    access: catalog::IndexMethod,
    ty: sql_types::postgres::Oid,
    name: Option<TableName<'_>>,
) -> error::Result<catalog::Oid> {
    let method = access.name();
    match (resolver.operator_class(access, ty, name)?, name) {
        (Some((oid, true)), _) => Ok(oid),
        (Some((_, false)), Some(class)) => Err(Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!(
                r#"operator class "{}" does not accept data type {}"#,
                class.table,
                ty.display_name()
            ),
        )
        .into()),
        (None, Some(class)) => Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(
                r#"operator class "{}" does not exist for access method "{method}""#,
                class.table
            ),
        )
        .into()),
        _ => {
            let mut diagnostic = Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(
                    r#"data type {} has no default operator class for access method "{method}""#,
                    ty.display_name()
                ),
            );
            diagnostic.hint = Some(format!("You must specify a {method} operator class or define a default {method} operator class for the data type."));
            Err(diagnostic.into())
        }
    }
}

pub(crate) fn gin_class(
    resolver: Resolver<'_, '_>,
    class: &TableNameSyntax<'_>,
    ty: sql_types::postgres::Oid,
) -> error::Result<catalog::IndexAccess> {
    let name = object_name(class)?;
    match resolver.gin_class(name, ty)? {
        Some((access, true)) => Ok(access),
        Some((_, false)) => Err(Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!(r#"operator class "{}" does not accept data type {}"#, name.table, ty.display_name()),
        ).into()),
        None => Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"operator class "{}" does not exist for access method "gin""#, name.table),
        ).into()),
    }
}

/// The native index encoders implement default ordering only. Resolve the
/// explicit name through pg_opclass before selecting an encoding.
pub(crate) fn btree_class(
    resolver: Resolver<'_, '_>,
    class: &TableNameSyntax<'_>,
    ty: sql_types::postgres::Oid,
) -> error::Result<Option<Oid>> {
    let name = object_name(class)?;
    let method = catalog::IndexMethod::Btree;
    let oid = resolve_class(resolver, method, ty, Some(name))?;
    if matches!(oid, catalog::TEXT_PATTERN_OPS | catalog::RECORD_IMAGE_OPS) || resolver.native_btree_order(oid)? {
        return Ok(Some(oid));
    }
    if resolver.operator_class(method, ty, None)? != Some((oid, true)) {
        return Err(sql_error::unsupported());
    }
    Ok(None)
}

pub(crate) fn binary_operator(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    syntax: parser::OperatorSyntax<'_>,
    behavior: DropBehavior,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    use parser::OperatorAction;
    let name = object_name(&syntax.name)?;
    let if_exists = matches!(syntax.action, OperatorAction::Drop { if_exists: true });
    if if_exists {
        if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
            crate::notices::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
            return Ok("DROP OPERATOR");
        }
        for node in syntax.left.into_iter().chain([syntax.right]) {
            if node.kind() != parser::NodeKind::Missing && !crate::types::type_drop::signature_exists(resolver, node, notices)? {
                return Ok("DROP OPERATOR");
            }
        }
    }
    let resolve = if matches!(syntax.action, OperatorAction::Drop { .. }) {
        crate::types::identity_type
    } else { signature_type };
    let left = syntax.left.map(|node| resolve(resolver, node)).transpose()?;
    let lhs = left.as_ref().map_or(Oid::INVALID, |ty| ty.oid());
    let right = resolve(resolver, syntax.right)?;
    let lookup = || -> error::Result<Oid> {
        resolver
            .operator_oid(
                (!name.schema.is_empty()).then_some(name.schema),
                name.table,
                lhs,
                right.oid(),
            )?
            .ok_or_else(|| catalog::Error::MissingMember("operator", name.table.into()).into())
    };
    match syntax.action {
        OperatorAction::Create { function, commutes, merges, negator, restrict } => {
            let f = object_name(&function)?;
            let args = left.into_iter().chain([right.clone()]).collect::<Vec<_>>();
            for ty in &args {
                if !ty.oid().is_builtin() {
                    resolver.require_type_usage(ty.oid())?;
                }
            }
            let proc = resolver
                .typed_function_oid(
                    (!f.schema.is_empty()).then_some(f.schema),
                    f.table,
                    &args,
                )?
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("function {} does not exist", f.table),
                    )
                })?;
            resolver.require_execute(proc)?;
            let restrict = if let Some(restrict) = restrict {
                let f = object_name(&restrict)?;
                let args = [Oid::INTERNAL, Oid::OID, Oid::INTERNAL, Oid::INT4];
                let oid = resolver.function_oid((!f.schema.is_empty()).then_some(f.schema), f.table, &args)?
                    .ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                        format!("function {}(internal, oid, internal, integer) does not exist", f.table)))?;
                resolver.require_execute(oid)?;
                oid
            } else {
                Oid::INVALID
            };
            let target = resolver.creation_target(name)?;
            let negator = negator.as_ref().map(object_name).transpose()?;
            if negator.is_some_and(|n| !n.schema.is_empty() && n.schema != target.schema) {
                return Err(sql_error::unsupported());
            }
            // Resolve references on the search path before reserving a local
            // shell. A reciprocal link may already belong to another pair.
            let negator = if let Some(peer) = negator {
                let existing = resolver.operator_oid((!peer.schema.is_empty()).then_some(peer.schema),
                    peer.table, lhs, right.oid())?;
                if let Some(id) = existing {
                    if let Some((linked, other)) = resolver.operator_negator(id)? {
                        let current = resolver.operator_oid(Some(target.schema), target.table, lhs, right.oid())?;
                        if current != Some(linked) {
                            return Err(Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION,
                                format!("negator operator {} is already the negator of operator {other}", peer.table)).into());
                        }
                    }
                }
                Some((peer.table, existing))
            } else { None };
            let options = catalog::OperatorOptions { commutes, merges, negator, restrict };
            ddl.create_operator(target, lhs, right.oid(), proc, options)?;
            Ok("CREATE OPERATOR")
        }
        OperatorAction::Transfer(dest) => {
            ddl.transfer(
                catalog::SchemaObject::Operator(lookup()?),
                std::str::from_utf8(dest)?,
            )?;
            Ok("ALTER OPERATOR")
        }
        OperatorAction::Drop { .. } => {
            let oid = match lookup() {
                Ok(oid) => oid,
                Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::MissingMember(..))) => {
                    if if_exists {
                        notices.push((SqlState::SUCCESSFUL_COMPLETION,
                            format!("operator {} does not exist, skipping", name.table)));
                        return Ok("DROP OPERATOR");
                    }
                    let prefix = if lhs == Oid::INVALID { String::new() } else {
                        format!("{} ", resolver.format_type(lhs, None)?)
                    };
                    return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION, format!(
                        "operator does not exist: {prefix}{} {}", name.table, resolver.format_type(right.oid(), None)?
                    )).into());
                }
                Err(error) => return Err(error),
            };
            let label = resolver.operator_label(oid)?;
            let objects = resolver.operator_dependents(oid)?;
            crate::notices::report_drop(ddl.drop_operator(oid, behavior), behavior, label, objects, notices)?;
            Ok("DROP OPERATOR")
        }
    }
}

pub(crate) fn execute(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    syntax: OperatorClassSyntax<'_>,
    behavior: DropBehavior,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let method_name = std::str::from_utf8(syntax.method)?;
    if resolver.access_method_oid(method_name)?.is_none() {
        return Err(catalog::Error::MissingMember("access method", method_name.into()).into());
    }
    let method = match syntax.method {
        b"btree" => catalog::IndexMethod::Btree,
        b"hash" => catalog::IndexMethod::Hash,
        _ => return Err(sql_error::unsupported()),
    };
    let name = object_name(&syntax.name)?;
    let family_id = |name: TableName<'_>| -> error::Result<Oid> {
        resolver.operator_family_oid(method, name)?.ok_or_else(||
            catalog::Error::MissingMember("operator family", name.table.into()).into())
    };
    match syntax.action {
        OperatorClassAction::CreateFamily => {
            ddl.create_operator_family(resolver.creation_target(name)?, method)?;
            Ok("CREATE OPERATOR FAMILY")
        }
        OperatorClassAction::AddMembers(members) => {
            let family = family_id(name)?;
            let changes = members.into_iter().map(|member| -> error::Result<_> {
                let left = signature_type(resolver, member.left)?.oid();
                let unary = member.right.kind() == parser::NodeKind::Missing;
                let right = if unary { left } else { signature_type(resolver, member.right)?.oid() };
                let number = i64::try_from(member.number).map_err(|_| sql_error::unsupported())?;
                if let Some((a, b)) = member.pair {
                    if signature_type(resolver, a)?.oid() != left || signature_type(resolver, b)?.oid() != right {
                        return Err(sql_error::unsupported());
                    }
                }
                Ok(match member.object {
                    MemberObject::Operator(op) => {
                        let op = object_name(&op)?;
                        let operator = resolver.operator_oid((!op.schema.is_empty()).then_some(op.schema), op.table, left, right)?
                            .ok_or_else(|| catalog::Error::MissingMember("operator", op.table.into()))?;
                        catalog::FamilyChange::AddOperator { left, right, strategy: number, operator }
                    }
                    MemberObject::Function(func) => {
                        let func = object_name(&func)?;
                        let args = [left, right];
                        let signature = if unary { &args[..1] } else { &args[..] };
                        let function = resolver.function_oid((!func.schema.is_empty()).then_some(func.schema), func.table, signature)?
                            .ok_or_else(|| catalog::Error::MissingMember("function", func.table.into()))?;
                        let (result, _) = resolver.routine_result_and_volatility(function)?;
                        let invalid = match (method, number) {
                            (catalog::IndexMethod::Hash, 1) if !unary => Some("hash function 1 must have one argument"),
                            (catalog::IndexMethod::Hash, 1) if result != Oid::INT4 => Some("hash function 1 must return integer"),
                            (catalog::IndexMethod::Hash, 2) if unary => Some("hash function 2 must have two arguments"),
                            (catalog::IndexMethod::Hash, 2) if result != Oid::INT8 => Some("hash function 2 must return bigint"),
                            (catalog::IndexMethod::Btree, 1) if unary => Some("ordering comparison functions must have two arguments"),
                            (catalog::IndexMethod::Btree, 1) if result != Oid::INT4 => Some("ordering comparison functions must return integer"),
                            _ => None,
                        };
                        if let Some(message) = invalid {
                            return Err(Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION, message).into());
                        }
                        catalog::FamilyChange::AddSupport { left, right, number, function }
                    }
                })
            }).collect::<error::Result<Vec<_>>>()?;
            ddl.alter_operator_family(family, &changes)?;
            Ok("ALTER OPERATOR FAMILY")
        }
        OperatorClassAction::DropOperator { number, left, right } => {
            let strategy = i64::try_from(number).map_err(|_| sql_error::unsupported())?;
            ddl.alter_operator_family(family_id(name)?, &[catalog::FamilyChange::DropOperator {
                left: signature_type(resolver, left)?.oid(), right: signature_type(resolver, right)?.oid(), strategy,
            }])?;
            Ok("ALTER OPERATOR FAMILY")
        }
        OperatorClassAction::Transfer { family, dest } => {
            let (object, tag) = if family {
                let id = resolver.operator_family_oid(method, name)?.ok_or_else(|| {
                    catalog::Error::MissingMember("operator family", name.table.into())
                })?;
                (
                    catalog::SchemaObject::OperatorFamily(id),
                    "ALTER OPERATOR FAMILY",
                )
            } else {
                let id = resolver.operator_class_oid(method, name)?.ok_or_else(|| {
                    catalog::Error::MissingMember("operator class", name.table.into())
                })?;
                (
                    catalog::SchemaObject::OperatorClass(id),
                    "ALTER OPERATOR CLASS",
                )
            };
            ddl.transfer(object, std::str::from_utf8(dest)?)?;
            Ok(tag)
        }
        OperatorClassAction::Create {
            input, family,
            default,
            members,
        } => {
            let input = signature_type(resolver, input)?;
            let mut operators = vec![Oid::INVALID; method.strategies()];
            let mut support = None;
            for member in members {
                if signature_type(resolver, member.left)? != input {
                    return Err(sql_error::unsupported());
                }
                if member.right.kind() == parser::NodeKind::Missing {
                    let MemberObject::Function(function) = member.object else { return Err(sql_error::syntax()) };
                    if method != catalog::IndexMethod::Hash || member.number != 1 || support.is_some() {
                        return Err(sql_error::unsupported());
                    }
                    if let Some((a, b)) = member.pair {
                        if signature_type(resolver, a)? != input || signature_type(resolver, b)? != input {
                            return Err(sql_error::unsupported());
                        }
                    }
                    let function = object_name(&function)?;
                    let schema = (!function.schema.is_empty()).then_some(function.schema);
                    support = Some(resolver.function_oid(schema, function.table, &[input.oid()])?
                        .ok_or_else(|| catalog::Error::MissingMember("function", function.table.into()))?);
                    continue;
                }
                let right = signature_type(resolver, member.right)?;
                match member.object {
                    MemberObject::Operator(op) if right == input => {
                        let op = object_name(&op)?;
                        let symbol = op.table;
                        let slot = member
                            .number
                            .checked_sub(1)
                            .and_then(|i| operators.get_mut(i as usize))
                            .filter(|v| **v == Oid::INVALID)
                            .ok_or_else(sql_error::unsupported)?;
                        let ty = resolver.format_type(input.oid(), None)?;
                        *slot = resolver
                            .operator_oid(
                                (!op.schema.is_empty()).then_some(op.schema),
                                symbol,
                                input.oid(),
                                input.oid(),
                            )?
                            .ok_or_else(|| {
                                Diagnostic::error(
                                    SqlState::UNDEFINED_FUNCTION,
                                    format!("operator does not exist: {ty} {symbol} {ty}"),
                                )
                            })?;
                    }
                    MemberObject::Function(function) if support.is_none() => {
                        let (number, arguments, _) = method
                            .partition_support(input.builtin().ok_or_else(sql_error::unsupported)?);
                        if member.number != number || right.builtin() != Some(arguments[1]) {
                            return Err(sql_error::unsupported());
                        }
                        let function = object_name(&function)?;
                        let schema = (!function.schema.is_empty()).then_some(function.schema);
                        support = Some(
                            resolver
                                .function_oid(schema, function.table, &arguments)?
                                .ok_or_else(|| {
                                    Diagnostic::error(
                                        SqlState::UNDEFINED_FUNCTION,
                                        format!(
                                            "function {}({}, {}) does not exist",
                                            function.table,
                                            arguments[0].display_name(),
                                            arguments[1].display_name()
                                        ),
                                    )
                                })?,
                        );
                    }
                    _ => return Err(sql_error::unsupported()),
                }
            }
            if operators.contains(&Oid::INVALID) {
                return Err(sql_error::unsupported());
            }
            ddl.create_operator_class(
                resolver.creation_target(name)?,
                OperatorClassDefinition {
                    family: family.as_ref().map(|f| family_id(object_name(f)?)).transpose()?,
                    input: input.oid(),
                    default,
                    method,
                    operators,
                    support,
                },
            )?;
            Ok("CREATE OPERATOR CLASS")
        }
        OperatorClassAction::Drop { family, if_exists } => {
            if if_exists && !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
                crate::notices::missing_object("schema", name.schema, SqlState::INVALID_SCHEMA_NAME, true, notices)?;
                return Ok(if family { "DROP OPERATOR FAMILY" } else { "DROP OPERATOR CLASS" });
            }
            let (tag, kind, oid) = if family {
                (
                    "DROP OPERATOR FAMILY",
                    "family",
                    resolver.operator_family_oid(method, name)?,
                )
            } else {
                (
                    "DROP OPERATOR CLASS",
                    "class",
                    resolver.operator_class_oid(method, name)?,
                )
            };
            let method = method.name();
            let Some(oid) = oid else {
                let message = format!(
                    r#"operator {kind} "{}" does not exist for access method "{method}""#,
                    name.table
                );
                if if_exists {
                    notices.push((
                        SqlState::SUCCESSFUL_COMPLETION,
                        format!("{message}, skipping"),
                    ));
                    return Ok(tag);
                }
                return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT, message).into());
            };
            if family {
                ddl.drop_operator_family(oid, behavior)?;
            } else {
                let objects = resolver.class_dependents(oid)?;
                let label = format!("operator class {} for access method {method}", name.table);
                crate::notices::report_drop(
                    ddl.drop_operator_class(oid, behavior),
                    behavior,
                    label,
                    objects,
                    notices,
                )?;
            }
            Ok(tag)
        }
    }
}
