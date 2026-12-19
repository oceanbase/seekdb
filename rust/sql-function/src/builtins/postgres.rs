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

//! PostgreSQL session services and polymorphic scalar procedures.
use super::cast::{append_output, postgres_text as render, text};
use crate::{FunctionCall, FunctionError as Error};
use sql_types::{
    postgres::{
        routines::{Implementation, SessionFunction},
        Array,
    },
    Oid,
};
use values::ScalarValue;

pub(crate) fn session(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let Implementation::Session(function) = call.info.implementation else {
        return Err(Error::InvalidProgram);
    };
    let function = match function {
        SessionFunction::ToJson(_) => {
            SessionFunction::ToJson(Some(call.argument_type(0)?.base_type().oid()))
        }
        SessionFunction::ToJsonb(_) => SessionFunction::ToJsonb(Some(call.argument_type(0)?.base_type().oid())),
        SessionFunction::ArrayPosition(_) => SessionFunction::ArrayPosition(call.argument_type(0)?.base_type().oid()),
        SessionFunction::JsonBuildObject | SessionFunction::JsonBuildArray => {
            let mut values = Vec::with_capacity(call.arguments().len());
            for (i, value) in call.arguments().iter().enumerate() {
                if value.is_null() {
                    values.push(ScalarValue::NULL);
                    continue;
                }
                let ty = Some(call.argument_type(i)?.base_type().oid());
                let conversion = if function == SessionFunction::JsonBuildObject && i % 2 == 0 {
                    SessionFunction::JsonKey(call.argument_type(i)?.base_type().oid())
                } else {
                    SessionFunction::ToJsonb(ty)
                };
                values.push(call.context().services.call(conversion, std::slice::from_ref(value))?);
            }
            return call.context().services.call(function, &values);
        }
        _ => function,
    };
    let services = call.context().services;
    let Some(start) = function.variadic_start() else {
        return services.call(function, call.arguments());
    };
    let mut arguments = call.arguments().to_vec();
    for (index, value) in arguments.iter_mut().enumerate().skip(start) {
        if value.is_null() {
            continue;
        }
        let source = call.argument_type(index)?;
        let mut output = String::new();
        append_output(
            call.context(),
            &mut output,
            value.view(source)?,
            source.base_type().oid(),
        )?;
        *value = text(output);
    }
    services.call(function, &arguments)
}

pub(crate) fn serial_sequence(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    call.context()
        .services
        .serial_sequence(&call.text(0)?, &call.text(1)?)
}

pub(crate) fn view_definition(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let pretty = match call.arguments().get(1) {
        Some(value) => value.as_i64()?.ok_or(Error::TypeMismatch)? != 0,
        None => false,
    };
    call.context()
        .services
        .view_definition(call.value(0)?, pretty)
}

pub(crate) fn next_value(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let id = Oid::try_from(integer(call, 0)?).map_err(|_| Error::InvalidText)?;
    call.context()
        .services
        .next_value(id)
        .map(ScalarValue::bigint)
}

pub(crate) fn quote_ident(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    call.text_result(&sql_types::postgres::identifier::quote(
        call.text(0)?.into_owned(),
    ))
}

fn integer(call: &FunctionCall<'_>, index: usize) -> Result<i64, Error> {
    call.value(index)?.as_i64()?.ok_or(Error::TypeMismatch)
}

pub(crate) fn bit_and(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(integer(call, 0)? & integer(call, 1)?))
}

pub(crate) fn bit_or(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(integer(call, 0)? | integer(call, 1)?))
}

pub(crate) fn bit_xor(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(integer(call, 0)? ^ integer(call, 1)?))
}

pub(crate) fn bit_not(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(!integer(call, 0)?))
}

pub(crate) fn bit_shift_right(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = integer(call, 0)?;
    let shift = call.int4(1)? as u32;
    // int2 is promoted to a signed int in PostgreSQL before the shift.
    let result = match call.return_type().oid() {
        Oid::INT2 | Oid::INT4 => i64::from((value as i32).wrapping_shr(shift)),
        Oid::INT8 => value.wrapping_shr(shift),
        _ => return Err(Error::TypeMismatch),
    };
    Ok(ScalarValue::bigint(result))
}

pub(crate) fn random(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    if call.arguments().is_empty() {
        return Ok(ScalarValue::double(fastrand::f64()));
    }
    let (lower, upper) = (integer(call, 0)?, integer(call, 1)?);
    if lower > upper {
        return Err(Error::InvalidRandomBounds);
    }
    Ok(ScalarValue::bigint(fastrand::i64(lower..=upper)))
}

pub(crate) fn regex(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let Implementation::Regex {
        insensitive,
        negate,
    } = call.info.implementation
    else {
        return Err(Error::InvalidProgram);
    };
    let input = call.text(0)?;
    let pattern = call.text(1)?;
    let cache = &call.info.pattern;
    let compiled;
    let regex = if let Some(re) = cache.get().filter(|re| re.as_str() == pattern) {
        re
    } else {
        compiled = regex::RegexBuilder::new(&pattern)
            .case_insensitive(insensitive)
            .dot_matches_new_line(true)
            .build()
            .map_err(|_| Error::InvalidRegularExpression)?;
        cache.get_or_init(|| compiled.clone());
        &compiled
    };
    Ok(ScalarValue::boolean(regex.is_match(&input) != negate))
}

pub(crate) fn array(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use Implementation::*;
    let op = call.info.implementation;
    let (left, right) = (call.value(0)?, call.value(1)?);
    match op {
        ArrayConcat if left.is_null() => return Ok(right.clone()),
        ArrayConcat if right.is_null() => return Ok(left.clone()),
        _ if left.is_null() => return Ok(ScalarValue::NULL),
        _ => {}
    }
    let ty = call.argument_type(0)?.base_type().oid();
    let literal = call.text(0)?;
    let mut array = Array::parse(&literal, ty).ok_or(Error::InvalidText)?;
    if matches!(op, ArrayLength | ArrayUpper) {
        let dim = right.as_i64()?.and_then(|n| n.checked_sub(1))
            .and_then(|n| array.dimensions.get(n as usize));
        return Ok(dim.map_or(ScalarValue::NULL, |d| {
            let n = i64::from(d.len);
            ScalarValue::bigint(if matches!(op, ArrayUpper) { i64::from(d.lower) + n - 1 } else { n })
        }));
    }
    if matches!(op, ArrayRemove) {
        if array.dimensions.len() > 1 { return Err(Error::InvalidText); }
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        let needle = (!right.is_null())
            .then(|| render(right, element))
            .transpose()?;
        // The array parser and scalar renderer normalize element values.
        // Floating point equality additionally treats both zeros as equal.
        array.elements.retain(|value| match (value, &needle) {
            (Some(a), Some(b)) if matches!(element, Oid::FLOAT4 | Oid::FLOAT8) => {
                a != b && a.parse::<f64>().ok() != b.parse::<f64>().ok()
            }
            _ => *value != needle,
        });
        return Ok(text(Array::vector(array.lower(), array.elements).to_string()));
    }
    let values = array.elements;
    match (
        op,
        right.as_i64().ok().flatten(),
        right.as_bytes().ok().flatten(),
    ) {
        (ArrayPredicate(predicate), _, Some(_)) => {
            use sql_types::postgres::routines::ArrayPredicate::*;
            let rhs = call.text(1)?;
            let other = Array::parse(&rhs, ty).ok_or(Error::InvalidText)?.elements;
            let (haystack, needles) = match predicate {
                ContainedBy => (other, values),
                Contains | Overlap => (values, other),
            };
            // NULL never compares equal, including to another NULL.
            let set: std::collections::HashSet<_> = haystack.into_iter().flatten().collect();
            let found = match predicate {
                Overlap => needles.iter().flatten().any(|item| set.contains(item)),
                Contains | ContainedBy => needles
                    .iter()
                    .all(|item| item.as_ref().is_some_and(|value| set.contains(value))),
            };
            Ok(ScalarValue::bigint(found.into()))
        }
        (ArrayConcat, _, Some(_)) => {
            let rhs = call.text(1)?;
            let mut result = Array::parse(&rhs, ty).ok_or(Error::InvalidText)?;
            if result.elements.is_empty() { return Ok(left.clone()); }
            if !values.is_empty() {
                if array.dimensions[1..] != result.dimensions[1..] { return Err(Error::InvalidText); }
                result.dimensions[0].lower = array.dimensions[0].lower;
                result.dimensions[0].len = result.dimensions[0].len.checked_add(array.dimensions[0].len)
                    .ok_or(Error::InvalidText)?;
                result.elements.splice(0..0, values);
            }
            Ok(text(result.to_string()))
        }
        (ArrayToString, _, Some(_)) => {
            let separator = call.text(1)?;
            Ok(text(
                values
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(&separator),
            ))
        }
        _ => Err(Error::TypeMismatch),
    }
}

/// Integer numeric templates: optional digit (9), forced digit (0), commas
/// and fill mode. Leave other templates unsupported until they can be evaluated.
pub(crate) fn format_integer(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let n = integer(call, 0)?;
    let pattern = call.text(1)?;
    let fill = pattern
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("FM"));
    let pattern = if fill { &pattern[2..] } else { &pattern };
    let slots = pattern
        .bytes()
        .filter(|ch| matches!(ch, b'0' | b'9'))
        .count();
    if slots == 0 || !pattern.bytes().all(|ch| matches!(ch, b'0' | b'9' | b',')) {
        return Err(Error::InvalidText);
    }
    let digits = n.unsigned_abs().to_string();
    let overflow = digits.len() > slots;
    let mut remaining = slots;
    let mut result = String::with_capacity(pattern.len() + 1);
    let mut started = false;
    for ch in pattern.bytes() {
        if ch == b',' {
            if started {
                result.push(',');
            } else if !fill {
                result.push(' ');
            }
            continue;
        }
        if !started && (remaining <= digits.len() || ch == b'0') {
            started = true;
            if n < 0 {
                result.push('-');
            } else if !fill {
                result.push(' ');
            }
        }
        if started {
            let digit = if overflow {
                '#'
            } else if remaining > digits.len() {
                '0'
            } else {
                digits.as_bytes()[digits.len() - remaining] as char
            };
            result.push(digit);
        } else if !fill {
            result.push(' ');
        }
        remaining -= 1;
    }
    Ok(text(result))
}
