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
use binding::declaration::object_name;
use catalog::{AggregateSpec, Oid, Resolver, TransitionSpec};
use parser::TableNameSyntax;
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
    let name = object_name(&TableNameSyntax::from_relation(node))?;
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
    let mut compatible_result = None;
    if oid.is_none() && !args.is_empty() && args.iter().all(|&arg|arg == args[0] && !arg.pseudo()) {
        oid = resolver.function_oid(schema, name.table, &vec![Oid::ANYCOMPATIBLE; args.len()])?;
        if oid.is_some() { compatible_result = Some(args[0]); }
    }
    let Some(oid) = oid else {
        // Support calls cannot insert run-time casts into the state loop.
        // Distinguish a uniquely coercible declaration from a missing one.
        use sql_types::postgres::routines::{CastMethod, Coercion};
        let mut match_types = None;
        for id in resolver.procedure_oids(schema, name.table)? {
            let signature = if let Some(signature) = sql_types::postgres::builtins::procedure::signature(id) {
                signature.args().to_vec()
            } else if id >= Oid::FIRST_USER && resolver.routine_kind(id)? == ProcedureKind::Function {
                let query::Candidate::Sql(function) = resolver.aggregate_callback(id)? else { continue };
                function.args.iter().map(|ty| ty.oid()).collect()
            } else { continue };
            if signature.len() != args.len() { continue; }
            let mut targets = signature;
            // If the transition uses the compatible family, its state
            // must already accept every argument without a runtime cast.
            if !targets.is_empty() && targets.iter().all(|&ty| ty==Oid::ANYCOMPATIBLE) {
                targets.fill(args[0]);
            }
            let mut runtime = false;
            let mut compatible = true;
            for (&from, &to) in args.iter().zip(&targets) {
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
                match_types = Some(targets);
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
        result: match resolver.routine_result_and_volatility(oid)?.0 {
            Oid::ANYCOMPATIBLE => compatible_result.unwrap_or(Oid::ANYCOMPATIBLE),
            ty => ty,
        },
    })
}

pub(super) struct Signature {
    pub inputs: Vec<Oid>,
    direct: Option<usize>,
    variadic: bool,
}

pub(super) fn signature(
    resolver: Resolver<'_, '_>,
    options: &[(&[u8], &parser::Node)],
) -> error::Result<Signature> {
    let invalid =
        |text: &str| Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, text.to_owned());
    let mut inputs = Vec::new();
    let mut star = false;
    let mut legacy = false;
    let mut direct = None;
    let mut variadic = false;
    for &(key, node) in options {
        let ordered = matches!(key, b"ordered" | b"ordered_variadic");
        if !ordered && !matches!(key, b"argument" | b"basetype" | b"star" | b"variadic") {
            continue;
        }
        if legacy || star || (matches!(key, b"basetype" | b"star") && !inputs.is_empty()) {
            return Err(invalid("aggregate input type specified more than once").into());
        }
        legacy = key == b"basetype";
        star = key == b"star";
        if star {
            continue;
        }
        let ty = if binding::declaration::declared_type_oid(resolver, node)? == Some(Oid::ANY) {
            Oid::ANY
        } else {
            binding::declaration::signature_type(resolver, node)?.oid()
        };
        if ordered {
            direct.get_or_insert(inputs.len());
        }
        // The trailing VARIADIC "any" describes both halves of a
        // hypothetical argument list, stored once in pg_proc.
        if variadic {
            if key == b"ordered_variadic" && ty == Oid::ANY && inputs.last() == Some(&ty) {
                continue;
            }
            return Err(invalid("VARIADIC parameter must be the last input parameter").into());
        }
        variadic = matches!(key, b"variadic" | b"ordered_variadic");
        inputs.push(ty);
    }
    if inputs.is_empty() && !star {
        return Err(invalid("aggregate input type must be specified").into());
    }
    Ok(Signature {
        inputs,
        direct,
        variadic,
    })
}

pub(super) fn bind(
    resolver: Resolver<'_, '_>,
    options: &[(&[u8], &parser::Node)],
    names: &[&[u8]],
    validate_input: impl Fn(String, sql_types::Oid) -> error::Result<()>,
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
    let Signature {
        inputs,
        direct,
        variadic,
    } = signature(resolver, options)?;
    let flag = |key: &[u8]| match option(key).map(|n| n.as_text()) {
        None | Some(b"false" | b"off") => Ok(false),
        Some(b"true" | b"on") => Ok(true),
        _ => Err(invalid("invalid boolean value for aggregate option")),
    };
    let hypothetical = flag(b"hypothetical")?;
    let extra = flag(b"finalfunc_extra")?;
    let ordered = if let Some(count) = direct {
        use catalog::AggregateFinalModify;
        use sql_types::postgres::builtins::procedure;
        if binding::declaration::declared_type_oid(resolver, required(b"stype", "stype")?)?
            != Some(Oid::INTERNAL)
            || option(b"initcond").is_some()
            || option(b"msfunc").is_some()
        {
            return Err(sql_error::unsupported());
        }
        let finish = required(b"finalfunc", "finalfunc")?;
        let mut final_args = vec![Oid::INTERNAL];
        final_args.extend_from_slice(if extra { &inputs } else { &inputs[..count] });
        let f = support(resolver, finish, &final_args)?;
        let kernel = procedure::ordered_kernel(f.oid).ok_or_else(sql_error::unsupported)?;
        let kind = procedure::ordered_set(kernel).ok_or_else(sql_error::unsupported)?;
        let definition = procedure::signature(kernel).ok_or_else(sql_error::unsupported)?;
        let step = support(
            resolver,
            required(b"sfunc", "sfunc")?,
            &[Oid::INTERNAL, Oid::ANY],
        )?;
        let expected = if kind.hypothetical() {
            procedure::ORDERED_SET_TRANSITION_MULTI
        } else {
            procedure::ORDERED_SET_TRANSITION
        };
        if step.oid != expected
            || definition.args() != inputs
            || definition.result != f.result
            || kind.hypothetical() != hypothetical
            || (definition.variadic != Oid::INVALID) != variadic
            || count != usize::from(kind != procedure::OrderedSet::Mode)
            || extra != (kind != procedure::OrderedSet::PercentileCont)
        {
            return Err(invalid("incompatible ordered-set aggregate support functions").into());
        }
        let modify = match option(b"finalfunc_modify").map(|v| v.as_text()) {
            None | Some(b"read_write") => AggregateFinalModify::ReadWrite,
            Some(b"shareable") => AggregateFinalModify::Shareable,
            Some(b"read_only") => AggregateFinalModify::ReadOnly,
            _ => return Err(invalid("invalid finalfunc_modify value").into()),
        };
        Some((kernel, modify))
    } else {
        if hypothetical || extra || option(b"finalfunc_modify").is_some() {
            return Err(sql_error::unsupported());
        }
        None
    };
    let transition = |moving: bool| -> error::Result<(TransitionSpec, Oid)> {
        let (state_key, step_key, final_key, seed_key) = if moving {
            ("mstype", "msfunc", "mfinalfunc", "minitcond")
        } else {
            ("stype", "sfunc", "finalfunc", "initcond")
        };
        let func = required(step_key.as_bytes(), step_key)?;
        let state =
            binding::declaration::signature_type(resolver, required(state_key.as_bytes(), state_key)?)?.oid();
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
                validate_input(seed.clone(), state)?;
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
                combine: Oid::INVALID,
                inverse,
                finish,
                initial,
            },
            result,
        ))
    };
    let (mut normal, result) = if let Some((kernel, _)) = ordered {
        let definition = resolver.aggregate(kernel)?;
        (
            TransitionSpec {
                step: definition.transition,
                combine: Oid::INVALID,
                state: definition.state_type,
                inverse: Oid::INVALID,
                finish: definition.final_function,
                initial: None,
            },
            definition.result_type,
        )
    } else {
        transition(false)?
    };
    if let Some(node) = option(b"combinefunc") {
        let state = normal.state;
        let function = support(resolver, node, &[state, state])?;
        if function.result != state {
            return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                format!("return type of combine function {} is not {}", function.name,
                    resolver.format_type(state, None)?)).into());
        }
        if state == Oid::INTERNAL && function.strict {
            return Err(invalid("combine function with transition type internal must not be declared STRICT").into());
        }
        normal.combine = function.oid;
    }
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
        let Some(node) = option(key) else {
            return Ok(0);
        };
        std::str::from_utf8(node.as_text())?
            .parse::<i32>()
            .map_err(|_| invalid("invalid aggregate transition space").into())
    };
    let parallel = match option(b"parallel").map(|node| node.as_text()) {
        None | Some(b"unsafe") => "u",
        Some(b"safe") => "s",
        Some(b"restricted") => "r",
        _ => {
            return Err(
                invalid("parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE").into(),
            )
        }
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
    let variadic = if variadic {
        inputs.last().and_then(|oid| oid.variadic_element())
            .ok_or_else(|| invalid("VARIADIC parameter must be an array"))?
    } else { Oid::INVALID };
    let names = names.iter().take(inputs.len()).map(|n| std::str::from_utf8(n).map(str::to_owned))
        .collect::<Result<Vec<_>,_>>()?;
    Ok(AggregateSpec {
        names,
        variadic,
        ordered,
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
