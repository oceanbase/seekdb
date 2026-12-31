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

use super::{function_cost, function_volatility, Compiler, Ddl, Notices};
use catalog::{Oid, Resolver, TableName};
use crate::DropBehavior;
use binding::declaration::RoutineSignature;
use parser::{FunctionSyntax, RoutineTarget};
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;

pub(super) fn validate_attributes(offset: Option<usize>) -> error::Result<()> {
    if let Some(offset) = offset {
        return Err(Diagnostic::error(
            SqlState::INVALID_FUNCTION_DEFINITION,
            "invalid attribute in procedure definition",
        )
        .at_offset(offset)
        .into());
    }
    Ok(())
}

pub(super) fn drop_tag(target: RoutineTarget) -> &'static str {
    match target {
        RoutineTarget::Function => "DROP FUNCTION",
        RoutineTarget::Procedure => "DROP PROCEDURE",
        RoutineTarget::Aggregate => "DROP AGGREGATE",
        RoutineTarget::Routine => "DROP ROUTINE",
    }
}

pub(super) fn existing_oid(
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    syntax: &FunctionSyntax<'_>,
    args: &[SqlType],
    notices: &mut Notices,
) -> error::Result<Option<Oid>> {
    let mut full_signature = None;
    if matches!(
        syntax.target,
        RoutineTarget::Procedure | RoutineTarget::Routine
    ) && !syntax.omitted_signature
        && !syntax.explicit_parameter_modes()
    {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        let candidates = resolver.procedure_candidates(schema, name.table, args.len())?;
        for candidate in candidates {
            if candidate.output_only.is_empty()
                || !candidate
                    .signature
                    .args
                    .iter()
                    .map(SqlType::oid)
                    .eq(args.iter().map(SqlType::oid))
            {
                continue;
            }
            if full_signature.is_some()
                || resolver
                    .typed_function_oid(schema, name.table, args)?
                    .is_some()
            {
                return Err(Diagnostic::error(
                    SqlState::AMBIGUOUS_FUNCTION,
                    format!(
                        r#"{} name "{}" is not unique"#,
                        syntax.target.label(),
                        name.table
                    ),
                )
                .into());
            }
            full_signature = Some(candidate.signature.oid);
        }
    }

    if full_signature.is_some() {
        return Ok(full_signature);
    }
    let signature = RoutineSignature {
        name,
        target: syntax.target,
        args: (!syntax.omitted_signature).then_some(args),
    };
    let oid = if syntax.if_exists {
        let Some(oid) = signature.resolve_optional(resolver)? else {
            let types = syntax.args.iter().zip(args)
                .map(|((_, node), ty)| crate::types::type_drop::signature_label(resolver, node, ty.oid()))
                .collect::<Result<Vec<_>, _>>()?.join(",");
            let label = format!("{} {}({types})", syntax.target.label(), signature.qualified_name());
            notices.push((SqlState::SUCCESSFUL_COMPLETION, format!("{label} does not exist, skipping")));
            return Ok(None);
        };
        oid
    } else {
        signature.resolve(resolver)?
    };
    Ok(Some(oid))
}

pub(super) fn apply(
    compiler: &(impl Compiler + crate::host::Execution),
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: Resolver<'_, '_>,
    oid: Oid,
    syntax: FunctionSyntax<'_>,
    behavior: DropBehavior,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    let drop_tag = drop_tag(syntax.target);
    if let Some(alter) = syntax.alter {
        validate_attributes(syntax.invalid_attribute)?;
        use catalog::FunctionChange;
        use parser::FunctionAlter;
        match alter {
            FunctionAlter::Setting(action) => {
                let change = if action.kind() == parser::NodeKind::ResetParameter
                    && action.as_text().eq_ignore_ascii_case(b"all")
                {
                    FunctionChange::ResetSettings
                } else {
                    let (name, value) = compiler.setting(action)?;
                    FunctionChange::Setting { name, value }
                };
                ddl.alter_function(compiler, oid, change)?;
            }
            FunctionAlter::Rename(name) => {
                ddl.alter_function(compiler, oid, FunctionChange::RenameFunction(std::str::from_utf8(name)?))?
            }
            FunctionAlter::SetSchema(schema) => ddl.transfer(
                catalog::SchemaObject::Procedure(oid),
                std::str::from_utf8(schema)?,
            )?,
            FunctionAlter::Cost(value) => {
                ddl.alter_function(compiler, oid, FunctionChange::Cost(function_cost(value)?))?
            }
            FunctionAlter::Leakproof(leakproof) => {
                ddl.alter_function(compiler, oid, FunctionChange::Leakproof(leakproof))?
            }
            FunctionAlter::Volatility(value) => {
                ddl.alter_function(compiler, oid, FunctionChange::Volatility(function_volatility(&value)))?
            }
            FunctionAlter::Strict(strict) => {
                ddl.alter_function(compiler, oid, FunctionChange::Strict(strict))?
            }
            FunctionAlter::Owner(name) => {
                ddl.alter_function(compiler, oid, FunctionChange::Owner(std::str::from_utf8(name)?))?
            }
            FunctionAlter::Security(definer) => {
                ddl.alter_function(compiler, oid, FunctionChange::Security(definer))?
            }
        }
        return Ok(match syntax.target {
            RoutineTarget::Procedure => "ALTER PROCEDURE",
            RoutineTarget::Routine => "ALTER ROUTINE",
            _ => "ALTER FUNCTION",
        });
    }
    let label = format!(
        "function {}",
        resolver.object_name(catalog::Oid::REGPROCEDURE, oid)?
    );
    let objects = resolver.function_dependents(oid)?;
    crate::notices::report_drop(
        ddl.drop_function(oid, behavior),
        behavior,
        label,
        objects,
        notices,
    )?;
    compiler.invalidate(oid);
    Ok(drop_tag)
}
