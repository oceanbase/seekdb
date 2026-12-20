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

//! Resolve ordinary and moving aggregate signatures under the caller's
//! search path before publishing either support set.
use super::{object, Oid, Resolver, TableNameSyntax};
use catalog::{AggregateSpec, TransitionSpec};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::routines::ProcedureKind;

struct Support {
    oid: Oid,
    strict: bool,
    result: Oid,
    name: String,
}

fn support(
    resolver: Resolver<'_, '_>,
    node: &parser::Node,
    args: &[Oid],
) -> error::Result<Support> {
    let name = object(TableNameSyntax::from_relation(node))?;
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    let label = if let Some(s) = schema {
        format!("{s}.{}", name.table)
    } else {
        name.table.to_owned()
    };
    let mut oid = resolver.function_oid(schema, name.table, args)?;
    // A polymorphic transition can serve a concrete input without a cast.
    if oid.is_none() {
        if let [state, input] = args {
            if *input != Oid::ANYELEMENT {
                oid = resolver.function_oid(schema, name.table, &[*state, Oid::ANYELEMENT])?;
            }
        }
    }
    let Some(oid) = oid else {
        // Support calls cannot insert run-time casts into the state loop.
        // Distinguish a uniquely coercible declaration from a missing one.
        use sql_types::postgres::routines::{CastMethod, Coercion};
        let mut match_types = None;
        for id in resolver.procedure_oids(schema, name.table)? {
            let Some(signature) = sql_types::postgres::builtins::procedure::signature(id)
                .filter(|s| s.args.len() == args.len())
            else {
                continue;
            };
            let mut runtime = false;
            let mut compatible = true;
            for (&from, &to) in args.iter().zip(signature.args) {
                if from == to {
                    continue;
                }
                let Some(cast) = resolver
                    .cast(from, to)?
                    .filter(|c| c.context == Coercion::Implicit)
                else {
                    compatible = false;
                    break;
                };
                runtime |= cast.method != CastMethod::Binary;
            }
            if compatible && runtime {
                if match_types.is_some() {
                    match_types = None;
                    break;
                }
                match_types = Some(signature.args);
            }
        }
        if let Some(types) = match_types {
            let types = types
                .iter()
                .map(|&ty| resolver.format_type(ty, None))
                .collect::<Result<Vec<_>, _>>()?;
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "function {label}({}) requires run-time type coercion",
                    types.join(", ")
                ),
            )
            .into());
        }
        let types = args
            .iter()
            .map(|&ty| resolver.format_type(ty, None))
            .collect::<Result<Vec<_>, _>>()?;
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {label}({}) does not exist", types.join(", ")),
        )
        .into());
    };
    resolver.require_execute(oid)?;
    if resolver.routine_kind(oid)? != ProcedureKind::Function {
        return Err(Diagnostic::error(
            SqlState::WRONG_OBJECT_TYPE,
            format!("{label} is not a function"),
        )
        .into());
    }
    Ok(Support {
        oid,
        name: label,
        strict: resolver.routine_strict(oid)?,
        result: resolver.routine_result_and_volatility(oid)?.0,
    })
}

pub(super) fn bind(
    resolver: Resolver<'_, '_>,
    options: &[(&[u8], &parser::Node)],
) -> error::Result<AggregateSpec> {
    let option = |key: &[u8]| {
        options
            .iter()
            .rev()
            .find(|(name, _)| *name == key)
            .map(|(_, v)| *v)
    };
    let invalid =
        |text: &str| Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, text.to_owned());
    let required = |key: &[u8], label: &str| {
        option(key).ok_or_else(|| invalid(&format!("aggregate {label} must be specified")))
    };
    let mut inputs = Vec::new();
    let mut star = false;
    let mut legacy = false;
    for &(key, node) in options {
        match key {
            b"argument" | b"basetype" | b"star" => {
                if legacy || star || (key != b"argument" && !inputs.is_empty()) {
                    return Err(invalid("aggregate input type specified more than once").into());
                }
                legacy = key == b"basetype";
                star = key == b"star";
                if !star {
                    let ty = if crate::ddl::declared_type_oid(resolver, node)? == Some(Oid::ANY) {
                        Oid::ANY
                    } else {
                        crate::ddl::signature_type(resolver, node)?.oid()
                    };
                    inputs.push(ty);
                }
            }
            _ => {}
        }
    }
    if inputs.is_empty() && !star {
        return Err(invalid("aggregate input type must be specified").into());
    }
    let transition = |moving: bool| -> error::Result<(TransitionSpec, Oid)> {
        let (state_key, step_key, final_key, seed_key) = if moving {
            ("mstype", "msfunc", "mfinalfunc", "minitcond")
        } else {
            ("stype", "sfunc", "finalfunc", "initcond")
        };
        let func = required(step_key.as_bytes(), step_key)?;
        let state =
            crate::ddl::signature_type(resolver, required(state_key.as_bytes(), state_key)?)?.oid();
        let mut args = vec![state];
        args.extend_from_slice(&inputs);
        let check = |node: &parser::Node| -> error::Result<Support> {
            let step = support(resolver, node, &args)?;
            if step.result != state {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "return type of transition function {} is not {}",
                        step.name,
                        resolver.format_type(state, None)?
                    ),
                )
                .into());
            }
            Ok(step)
        };
        let step = check(func)?;
        let initial = option(seed_key.as_bytes())
            .map(|node| std::str::from_utf8(node.as_text()).map(str::to_owned))
            .transpose()?;
        if let Some(seed) = &initial {
            if state.is_builtin() && !state.pseudo() {
                crate::postgres_input(seed.clone(), state, -1)?;
            }
        } else if step.strict && inputs.first() != Some(&state) {
            return Err(invalid("must not omit initial value when transition function is strict and transition type is not compatible with input type").into());
        }
        let inverse = if moving {
            let inv = check(required(b"minvfunc", "minvfunc")?)?;
            if inv.strict != step.strict {
                return Err(invalid(
                    "strictness of aggregate's forward and inverse transition functions must match",
                )
                .into());
            }
            inv.oid
        } else {
            Oid::INVALID
        };
        let (finish, result) = if let Some(node) = option(final_key.as_bytes()) {
            let f = support(resolver, node, &[state])?;
            (f.oid, f.result)
        } else {
            (Oid::INVALID, state)
        };
        Ok((
            TransitionSpec {
                state,
                step: step.oid,
                inverse,
                finish,
                initial,
            },
            result,
        ))
    };
    let (normal, result) = transition(false)?;
    let moving = if options.iter().any(|(key, _)| key.starts_with(b"m")) {
        let (moving, ty) = transition(true)?;
        if ty != result {
            return Err(invalid("moving-aggregate implementation returns a different type than plain implementation").into());
        }
        Some(moving)
    } else {
        None
    };
    let space = |key: &[u8]| -> error::Result<i32> {
        let Some(node) = option(key) else { return Ok(0) };
        std::str::from_utf8(node.as_text())?.parse::<i32>()
            .map_err(|_| invalid("invalid aggregate transition space").into())
    };
    let parallel = match option(b"parallel").map(|node| node.as_text()) {
        None | Some(b"unsafe") => "u",
        Some(b"safe") => "s",
        Some(b"restricted") => "r",
        _ => return Err(invalid("parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE").into()),
    };
    let support = if let Some(node) = option(b"support") {
        let callback = support(resolver, node, &[Oid::INTERNAL])?;
        if callback.result != Oid::INTERNAL {
            return Err(invalid("support function must return type internal").into());
        }
        callback.oid
    } else {
        Oid::INVALID
    };
    Ok(AggregateSpec {
        inputs,
        support,
        space: space(b"sspace")?,
        moving_space: space(b"msspace")?,
        parallel,
        result,
        normal,
        moving,
    })
}
