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
use super::cast::{append_output, text};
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
        SessionFunction::RangeBound { upper, .. } => {
            SessionFunction::RangeBound { upper, subtype: call.return_type().oid() }
        }
        SessionFunction::ToJson(_) => {
            SessionFunction::ToJson(Some(call.argument_type(0)?.base_type().oid()))
        }
        SessionFunction::ToJsonb(_) => SessionFunction::ToJsonb(Some(call.argument_type(0)?.base_type().oid())),
        SessionFunction::EnumRange(_) => SessionFunction::EnumRange(call.argument_type(0)?.base_type().oid()),
        SessionFunction::EnumEndpoint { last, .. } => SessionFunction::EnumEndpoint {
            ty: call.argument_type(0)?.base_type().oid(), last,
        },
        SessionFunction::ArrayPositions(_) | SessionFunction::ArrayPosition(_) => {
            let array = call.argument_type(0)?.base_type();
            let search = |oid| match function {
                SessionFunction::ArrayPositions(_) => SessionFunction::ArrayPositions(oid),
                _ => SessionFunction::ArrayPosition(oid),
            };
            if array.enum_element().is_some() {
                // The session search kernel consumes canonical element text.
                // Enum elements are stored as member IDs, including after a rename.
                let mut args = call.arguments().to_vec();
                if let Some(id) = args[1].enum_member() {
                    args[1] = text(id.0.to_string());
                }
                return call.context().services.call(search(Oid::TEXT_ARRAY), &args);
            }
            search(array.domain_array_storage().unwrap_or(array.oid()))
        }
        SessionFunction::HashPartition { .. } => {
            // Preserve the type of each key, including typed NULLs, across
            // the untyped session service interface.
            let mut args = call.arguments()[..3].to_vec();
            for (i, value) in call.arguments().iter().enumerate().skip(3) {
                args.push(ScalarValue::bigint(call.argument_type(i)?.base_type().oid().0.into()));
                args.push(value.clone());
            }
            let variadic = call.info.description.variadic_array;
            return call.context().services.call(SessionFunction::HashPartition { variadic }, &args);
        }
        SessionFunction::JsonBuild { object, binary } => {
            // Report an unmatched key before attempting any key conversion.
            if object && !call.arguments().len().is_multiple_of(2) {
                return call.context().services.call(function, call.arguments());
            }
            if binary {
                if let Some(result) = scalar_jsonb(call, object)? {
                    return Ok(result);
                }
            }
            let mut values = Vec::with_capacity(call.arguments().len());
            for (i, value) in call.arguments().iter().enumerate() {
                if value.is_null() {
                    values.push(ScalarValue::NULL);
                    continue;
                }
                let ty = Some(call.argument_type(i)?.base_type().oid());
                let conversion = if object && i % 2 == 0 {
                    SessionFunction::JsonKey(call.argument_type(i)?.base_type().oid())
                } else if binary {
                    SessionFunction::ToJsonb(ty)
                } else {
                    SessionFunction::ToJson(ty)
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
            value.output_view(source)?,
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

pub(crate) fn count_nulls(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let nulls =
        call.info.description.function_oid == sql_types::postgres::builtins::procedure::NUM_NULLS;
    let count = call
        .arguments()
        .iter()
        .filter(|value| value.is_null() == nulls)
        .count();
    Ok(ScalarValue::integer(
        i32::try_from(count).map_err(|_| Error::ProgramLimit)?,
    ))
}

pub(crate) fn error_on_null(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let value = call.value(0)?;
    if value.is_null() {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
            "null value not allowed",
        ))));
    }
    Ok(value.clone())
}

pub(crate) fn boolean_combine(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sql_types::postgres::builtins::procedure::{BOOLAND_STATEFUNC, BOOLOR_STATEFUNC};
    let left = integer(call, 0)? != 0;
    let right = integer(call, 1)? != 0;
    Ok(ScalarValue::boolean(match call.info.description.function_oid {
        BOOLAND_STATEFUNC => left && right,
        BOOLOR_STATEFUNC => left || right,
        _ => return Err(Error::InvalidProgram),
    }))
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

fn tuple_id(call: &FunctionCall<'_>) -> Result<sql_types::postgres::TupleId, Error> {
    sql_types::postgres::TupleId::unpack(integer(call, 0)?).ok_or(Error::TypeMismatch)
}

pub(crate) fn tid_block(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(i64::from(tuple_id(call)?.block())))
}

pub(crate) fn tid_offset(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::integer(i32::from(tuple_id(call)?.offset())))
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
    let error = |e| Error::Function(Box::new(e));
    let matched = match cache.get() {
        Some(re) if re.source == pattern => re.is_match(&input),
        cached => {
            let re = super::regexp::Pattern::compile(&pattern, if insensitive { "i" } else { "" }).map_err(error)?;
            let matched = re.is_match(&input);
            if cached.is_none() {
                let _ = cache.set(re.into());
            }
            matched
        }
    };
    Ok(ScalarValue::boolean(matched.map_err(error)? != negate))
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
    let array = super::arrays::read(call, 0)?;
    if matches!(op, ArrayLength | ArrayUpper) {
        let dim = right.as_i64()?.and_then(|n| n.checked_sub(1))
            .and_then(|n| array.dimensions.get(n as usize));
        return Ok(dim.map_or(ScalarValue::NULL, |d| {
            let n = i64::from(d.len);
            ScalarValue::bigint(if matches!(op, ArrayUpper) { i64::from(d.lower) + n - 1 } else { n })
        }));
    }
    if matches!(op, ArrayRemove | ArrayReplace) {
        return super::arrays::edit_elements(call, array, ty, matches!(op, ArrayRemove));
    }
    if matches!(op, ArrayConcat) {
        let rhs = Array::parse(&call.text(1)?, ty).ok_or(Error::InvalidText)?;
        return super::arrays::concatenate(array, rhs);
    }
    if matches!(op, ArrayToString) {
        if right.is_null() { return Ok(ScalarValue::NULL); }
        let separator = call.text(1)?;
        let marker = if call.arguments().len() > 2 && !call.is_null(2)? {
            Some(call.text(2)?)
        } else { None };
        let mut array = array;
        let declaration = call.argument_type(0)?.base_type();
        if let Some(members) = declaration.enum_array_members() {
            members.render_array(&mut array).ok_or(Error::InvalidText)?;
        }
        let ty = declaration.domain_array_storage().unwrap_or(ty);
        if ty.is_calendar_array() {
            let services = call.context().services;
            values::array::format_calendar_elements(&mut array, ty, services.date_style(),
                |s| values::text_output::zone_at(services.time_zone()?, s)).ok_or(Error::InvalidTemporal)?;
        }
        let parts = array.elements.iter().filter_map(|item| item.as_deref().or(marker.as_deref()));
        return Ok(text(parts.collect::<Vec<_>>().join(&separator)));
    }
    let values = array.elements;
    match (
        op,
        right.as_i64().ok().flatten(),
        right.as_bytes().ok().flatten(),
    ) {
        (ArrayPredicate(predicate), _, Some(_)) => {
            use sql_types::postgres::routines::ArrayPredicate::*;
            let other = super::arrays::read(call, 1)?.elements;
            let (haystack, needles) = match predicate {
                ContainedBy => (other, values),
                Contains | Overlap => (values, other),
            };
            // NULL never compares equal, including to another NULL.
            let element = if call.argument_type(0)?.enum_element().is_some() {
                Oid::TEXT
            } else {
                ty.array_element().ok_or(Error::InvalidProgram)?
            };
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
        _ => Err(Error::TypeMismatch),
    }
}

// Keep conversion and error order for polymorphic inputs and null keys.
// No session conversion has run if an argument needs the general path.
fn scalar_jsonb(call: &FunctionCall<'_>, object: bool) -> Result<Option<ScalarValue>, Error> {
    use super::extended::stored_text;
    use json::postgres::jsonb::{Scalar, ScalarBuilder};

    let mut builder = ScalarBuilder::default();
    let mut key = None;
    for (i, arg) in call.arguments().iter().enumerate() {
        let ty = call.argument_type(i)?.base_type().oid();
        if object && i.is_multiple_of(2) {
            if arg.is_null() || !matches!(ty, Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN) {
                return Ok(None);
            }
            key = Some(stored_text(arg)?);
            continue;
        }
        let value = if arg.is_null() {
            Scalar::Null
        } else {
            match ty {
                Oid::BOOL => Scalar::Boolean(arg.as_i64()? == Some(1)),
                Oid::INT2 | Oid::INT4 | Oid::INT8 =>
                    Scalar::Integer(arg.as_i64()?.ok_or(Error::TypeMismatch)?),
                Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN => Scalar::Text(stored_text(arg)?),
                _ => return Ok(None),
            }
        };
        builder.push(key.take(), value).map_err(|e| super::cast::json_error("", e))?;
    }
    let bytes = builder.finish(object).map_err(|e| super::cast::json_error("", e))?;
    Ok(Some(ScalarValue::from_json_storage(Oid::JSONB, bytes)?))
}
