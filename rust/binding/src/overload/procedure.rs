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

use super::{sql_call, variadic_tail, Signature};
use crate::operand::input;
use crate::state::{Binder, Parameters};
use query::{Candidate, Expr, SqlFunction};
use sql_error::{Diagnostic, SqlState};
use super::resolve::{self, FunctionMatch, ResolutionError};
use std::sync::Arc;

fn positions(
    arguments: &[parser::Node],
    names: &[String],
    def: &SqlFunction,
) -> Option<Vec<usize>> {
    let mut order = Vec::new();
    for (i, node) in arguments.iter().enumerate() {
        let slot = match node.named_argument() {
            Some((name, _)) => names.iter().position(|s| s.as_bytes() == name)?,
            None => i,
        };
        if slot >= def.args.len() || order.contains(&slot) {
            return None;
        }
        order.push(slot);
    }
    let required = def.args.len() - def.defaults.len();
    (0..required).all(|i| order.contains(&i)).then_some(order)
}

pub(super) fn check_function_context(
    catalog: &dyn super::Builtins,
    schema: Option<&str>,
    name: &str,
    inputs: &[Option<sql_types::Oid>],
) -> error::Result<()> {
    let procedures = catalog.procedure_candidates(schema, name, inputs.len())?;
    if procedures.is_empty() {
        return Ok(());
    }
    let signatures = procedures
        .into_iter()
        .map(|proc| {
            let candidate = Candidate::Sql(proc.signature);
            let variadic = variadic_tail(&candidate);
            Signature(candidate, variadic, None)
        })
        .collect();
    match resolve::function_candidates(catalog, name, inputs, false, signatures) {
        Ok(FunctionMatch::Routine(_)) => {
            let types = inputs
                .iter()
                .map(|ty| ty.map_or("unknown", |oid| oid.display_name()))
                .collect::<Vec<_>>()
                .join(", ");
            let mut error = Diagnostic::error(
                SqlState::WRONG_OBJECT_TYPE,
                format!("{name}({types}) is a procedure"),
            );
            error.hint = Some("To call a procedure, use CALL.".into());
            Err(error.into())
        }
        Err(ResolutionError::Catalog(err)) => Err(err),
        _ => Ok(()),
    }
}

pub fn bind_procedure(
    resolver: ::catalog::Resolver<'_, '_>,
    name: ::catalog::TableName<'_>,
    offset: usize,
    arguments: &[parser::Node],
    parameters: Parameters<'_>,
    context: crate::BindingContext<'_>,
) -> error::Result<Expr> {
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let catalog = Binder::new(resolver, parameters);
    let mut named = false;
    let mut values = Vec::new();
    for argument in arguments {
        let node = match argument.named_argument() {
            Some((_, node)) => {
                named = true;
                node
            }
            None if named => {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "positional argument cannot follow named argument",
                )
                .at_offset(argument.span().start)
                .into())
            }
            None => argument,
        };
        values.push(crate::bind_scalar_expression(
            node,
            context,
            &catalog,
            crate::ScalarUse::ExecuteArgument,
        )?);
    }
    let inputs = values.iter().map(input).collect::<Vec<_>>();
    let available = resolver.procedure_candidates(schema, name.table, arguments.len())?;
    let mut candidates = Vec::new();
    let mut bindings = Vec::new();
    let mut output_slots = Vec::new();
    for candidate in available {
        let def = candidate.signature;
        let names = candidate.names;
        output_slots.push((def.oid, candidate.output_only));
        let mut signature = def.clone();
        if named {
            let Some(order) = positions(arguments, &names, &def) else {
                continue;
            };
            let matching = Arc::make_mut(&mut signature);
            matching.args = order.iter().map(|&i| def.args[i].clone()).collect();
            matching.defaults.clear();
            bindings.push((def, order));
        }
        let candidate = Candidate::Sql(signature);
        let expansion = (!named).then(|| variadic_tail(&candidate)).flatten();
        let mut signature = Signature(candidate, expansion, None);
        if signature.check_types(&catalog, &inputs, &values)? {
            candidates.push(signature);
        }
    }
    let selected =
        match resolve::function_candidates(&catalog, name.table, &inputs, false, candidates) {
            Ok(FunctionMatch::Routine(selected)) => selected.routine,
            Ok(_) => return Err(sql_error::unsupported()),
            Err(ResolutionError::Catalog(err)) => return Err(err),
            Err(err) => {
                let types = inputs
                    .iter()
                    .map(|ty| ty.map_or("unknown", |oid| oid.display_name()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let label = format!("{}({types})", name.table);
                let diagnostic = if matches!(err, ResolutionError::Ambiguous) {
                    Diagnostic::error(
                        SqlState::AMBIGUOUS_FUNCTION,
                        format!("procedure {label} is not unique"),
                    )
                } else if !resolver
                    .function_candidates(schema, name.table, &inputs)?
                    .is_empty()
                {
                    let mut d = Diagnostic::error(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("{label} is not a procedure"),
                    );
                    d.hint = Some("To call a function, use SELECT.".into());
                    d
                } else {
                    let mut d = Diagnostic::error(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("procedure {label} does not exist"),
                    );
                    d.detail = Some(if resolver.procedure_oids(schema, name.table)?.is_empty() {
                        "There is no procedure of that name.".into()
                    } else {
                        d.hint = Some("You might need to add explicit type casts.".into());
                        "No procedure of that name accepts the given argument types.".into()
                    });
                    d
                };
                return Err(diagnostic.at_offset(offset).into());
            }
        };
    let Candidate::Sql(mut def) = selected.0 else {
        return Err(sql_error::unsupported());
    };
    if named {
        let (original, order) = bindings
            .into_iter()
            .find(|(f, _)| f.oid == def.oid)
            .ok_or_else(sql_error::unsupported)?;
        let mut slots = vec![None; original.args.len()];
        for (slot, value) in order.into_iter().zip(values) {
            slots[slot] = Some(value);
        }
        let required = original.args.len() - original.defaults.len();
        values = slots
            .into_iter()
            .enumerate()
            .map(|(i, val)| {
                val.or_else(|| original.defaults.get(i.checked_sub(required)?).cloned())
                    .ok_or_else(sql_error::unsupported)
            })
            .collect::<error::Result<_>>()?;
        def = original;
    } else if let Some((start, element)) = selected.1 {
        let tail = values
            .split_off(start)
            .into_iter()
            .map(|value| {
                super::coerce(
                    &catalog,
                    value,
                    element.sql_type(),
                    super::Coercion::Implicit,
                )
            })
            .collect::<error::Result<_>>()?;
        values.push(super::array_constructor(&catalog, tail, 0)?);
    }
    let (_, slots) = output_slots
        .into_iter()
        .find(|(oid, _)| *oid == def.oid)
        .ok_or_else(sql_error::unsupported)?;
    for i in slots.into_iter().rev() {
        if i >= values.len() {
            return Err(sql_error::unsupported());
        }
        values.remove(i);
        Arc::make_mut(&mut def).args.remove(i);
    }
    if let Some(types) = selected.2 {
        super::polymorphic::specialize(&catalog, Arc::make_mut(&mut def), types, name.table)?;
    }
    sql_call(&catalog, def, values)
}
