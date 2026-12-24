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

use super::Notices;
use catalog::Resolver;
use parser::RoutineTarget;
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;
pub(super) use super::signature_type;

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

pub fn resolve_routine(
    resolver: Resolver<'_, '_>, name: catalog::TableName<'_>, args: &[SqlType],
    omitted_signature: bool, if_exists: bool, notices: &mut Notices,
    target: RoutineTarget, nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let Some(oid) = lookup_routine(resolver, name, args, omitted_signature, if_exists, notices, target, nodes)?
        else { return Ok(None) };
    if !target.accepts(resolver.routine_kind(oid)?) {
        let qualified = if name.schema.is_empty() { name.table.to_owned() } else { format!("{}.{}", name.schema, name.table) };
        let types = args.iter().map(|t| resolver.format_type(t.oid(), None)).collect::<Result<Vec<_>, _>>()?.join(", ");
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            format!("{qualified}({types}) is not a {}", target.label())).into());
    }
    Ok(Some(oid))
}

fn lookup_routine(
    resolver: Resolver<'_, '_>, name: catalog::TableName<'_>, args: &[SqlType],
    omitted_signature: bool, if_exists: bool, notices: &mut Notices,
    target: RoutineTarget, nodes: &[(Option<&[u8]>, &parser::Node)],
) -> error::Result<Option<catalog::Oid>> {
    let kind = target.label();
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let types = args
        .iter()
        .map(|t| resolver.format_type(t.oid(), None))
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let qualified = schema.map_or_else(|| name.table.to_owned(), |ns| format!("{ns}.{}", name.table));
    let signature = if target == RoutineTarget::Aggregate && args.is_empty() { "*" } else { &types };
    let label = format!("{kind} {qualified}({signature})");
    let oid = if omitted_signature {
        match resolver.procedure_oids(schema, name.table)?.as_slice() {
            [] => None,
            [oid] => Some(*oid),
            _ => {
                let mut report = Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION,
                    format!(r#"{kind} name "{qualified}" is not unique"#));
                report.hint = Some(format!("Specify the argument list to select the {kind} unambiguously."));
                return Err(report.into());
            }
        }
    } else {
        resolver.typed_function_oid(schema, name.table, args)?
    };
    let Some(oid) = oid else {
        if if_exists {
            let types = nodes.iter().zip(args).map(|((_, node), ty)| {
                super::type_drop::signature_label(resolver, node, ty.oid())
            }).collect::<Result<Vec<_>, _>>()?.join(",");
            let label = format!("{kind} {qualified}({types})");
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

pub fn check_routine_kind(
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

pub fn function_reference(
    resolver: Resolver<'_, '_>,
    reference: parser::FunctionReference<'_>,
    notices: &mut Notices,
) -> error::Result<catalog::Oid> {
    grant_function(resolver, reference, RoutineTarget::Function, notices)
}

pub fn grant_function(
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
    let oid = lookup_routine(resolver, name, &args, omitted, false, notices, kind, &[])?
        .ok_or_else(sql_error::unsupported)?;
    check_routine_kind(resolver, oid, kind, true)?;
    Ok(oid)
}
