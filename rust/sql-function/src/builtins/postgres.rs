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
        SessionFunction::RangeBound { upper, .. } => SessionFunction::RangeBound {
            upper, subtype: call.return_type().oid(),
        },
        SessionFunction::ToJson(_) => {
            SessionFunction::ToJson(Some(call.argument_type(0)?.base_type().oid()))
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

pub(crate) fn construct_point(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let coordinate = |i| call.value(i)?.as_float()?.ok_or(Error::TypeMismatch);
    Ok(text(sql_types::postgres::Point(coordinate(0)?, coordinate(1)?).to_string()))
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

pub(crate) fn array_dimensions(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let ty = call.argument_type(0)?.base_type();
    let codec = if ty.record_element().is_some() { Oid::TEXT_ARRAY } else { ty.oid() };
    let array = Array::parse(&call.text(0)?, codec).ok_or(Error::InvalidText)?;
    Ok(match call.info.implementation {
        Implementation::ArrayCardinality => ScalarValue::integer(array.elements.len() as i32),
        _ if array.dimensions.is_empty() => ScalarValue::NULL,
        Implementation::ArrayNDims => ScalarValue::integer(array.dimensions.len() as i32),
        Implementation::ArrayDims => text(array.dimensions.iter().map(ToString::to_string).collect()),
        _ => return Err(Error::InvalidProgram),
    })
}

pub(crate) fn array(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use Implementation::*;
    let op = call.info.implementation;
    let (left, right) = (call.value(0)?, call.value(1)?);
    match op {
        ArrayAppend | ArrayPrepend => {
            let prepend = matches!(op, ArrayPrepend);
            let (array, item) = if prepend { (right, left) } else { (left, right) };
            let ty = call.return_type().oid();
            let element = ty.array_element().ok_or(Error::InvalidProgram)?;
            let mut array = if array.is_null() {
                Array::default()
            } else {
                Array::parse(&call.text(usize::from(prepend))?, ty).ok_or(Error::InvalidText)?
            };
            if array.dimensions.len() > 1 {
                return Err(Error::ArrayRank);
            }
            let lower = array.dimensions.first().map_or(1, |d| d.lower);
            if prepend && lower == i32::MIN {
                return Err(Error::SignedOutOfRange {
                    width: sql_types::IntegerWidth::I32,
                    value: i128::from(lower) - 1,
                });
            }
            let len = i32::try_from(array.elements.len() + 1).map_err(|_| Error::ProgramLimit)?;
            lower.checked_add(len).ok_or(Error::ArrayLowerBound(lower))?;
            let item = (!item.is_null()).then(|| render(item, element)).transpose()?;
            let position = if prepend { 0 } else { array.elements.len() };
            array.elements.insert(position, item);
            return Ok(text(Array::vector(lower, array.elements).to_string()));
        }
        ArrayConcat if left.is_null() => return Ok(right.clone()),
        ArrayConcat if right.is_null() => return Ok(left.clone()),
        _ if left.is_null() => return Ok(ScalarValue::NULL),
        _ => {}
    }
    let ty = call.argument_type(0)?.base_type().oid();
    let literal = call.text(0)?;
    let mut array = Array::parse(&literal, ty).ok_or(Error::InvalidText)?;
    if matches!(op, ArrayRemove) {
        if array.dimensions.len() > 1 {
            return Err(Error::MultidimensionalRemove);
        }
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        let needle = (!right.is_null())
            .then(|| render(right, element))
            .transpose()?;
        let needle = needle.as_deref().map(|s| Array::element_key(element, s));
        array.elements.retain(|value| {
            value.as_deref().map(|s| Array::element_key(element, s)) != needle
        });
        let lower = array.dimensions.first().map_or(1, |dim| dim.lower);
        return Ok(text(Array::vector(lower, array.elements).to_string()));
    }
    if matches!(op, ArrayConcat) {
        let rhs = Array::parse(&call.text(1)?, ty).ok_or(Error::InvalidText)?;
        if array.dimensions.is_empty() { return Ok(right.clone()); }
        if rhs.dimensions.is_empty() { return Ok(left.clone()); }
        let mut shape = array.dimensions;
        let other = rhs.dimensions;
        if shape[1..] == other[1..] {
            shape[0].len += other[0].len;
        } else if shape[1..] == other {
            shape[0].len += 1;
        } else if other[1..] == shape {
            shape = other;
            shape[0].len += 1;
        } else {
            return Err(Error::IncompatibleArrays { left: shape.len(), right: other.len() });
        }
        array.elements.extend(rhs.elements);
        let result = Array::new(shape, array.elements).ok_or(Error::ProgramLimit)?;
        return Ok(text(result.to_string()));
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
            let element = ty.array_element().ok_or(Error::InvalidProgram)?;
            let set: std::collections::HashSet<_> = haystack.iter().flatten()
                .map(|s| Array::element_key(element, s)).collect();
            let matches = |item: &Option<String>| item.as_ref()
                .is_some_and(|s| set.contains(Array::element_key(element, s)));
            let found = match predicate {
                Overlap => needles.iter().any(matches),
                Contains | ContainedBy => needles.iter().all(matches),
            };
            Ok(ScalarValue::bigint(found.into()))
        }
        (ArrayLength | ArrayLower | ArrayUpper, Some(index), _) if index > 0 => {
            let Some(dim) = array.dimensions.get(index as usize - 1) else {
                return Ok(ScalarValue::NULL);
            };
            let value = match op {
                ArrayLower => i64::from(dim.lower),
                ArrayUpper => i64::from(dim.lower) + dim.len as i64 - 1,
                _ => dim.len as i64,
            };
            Ok(ScalarValue::bigint(value))
        }
        (ArrayLength | ArrayLower | ArrayUpper, _, _) => Ok(ScalarValue::NULL),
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
