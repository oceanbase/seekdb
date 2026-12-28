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

//! to_json uses type output for scalar values and the live row descriptor for records.
use super::{text_arg, Calls, Diagnostic, ScalarValue, SqlState};
use sql_types::{postgres::Array, Oid, SqlType};

fn quote(value: &str) -> error::Result<String> {
    serde_json::to_string(value).map_err(|_| sql_error::invalid_row())
}

// The optional pretty flag separates only the outer row fields or
// array elements. Leave nested values, including embedded JSON, intact.
pub(super) fn line_feeds(raw: String) -> String {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut result = String::new();
    let mut start = 0;
    for (i, byte) in raw.bytes().enumerate() {
        if escaped { escaped = false; continue; }
        match byte {
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 1 => {
                result.push_str(&raw[start..=i]);
                result.push_str("\n ");
                start = i + 1;
            }
            _ => {}
        }
    }
    if start == 0 { return raw; }
    result.push_str(&raw[start..]);
    result
}

pub(super) fn record(args: &[ScalarValue]) -> error::Result<String> {
    let mut out = String::from("{");
    for (i, pair) in args.chunks_exact(2).enumerate() {
        if i != 0 { out.push(','); }
        out.push_str(&quote(text_arg(&pair[0])?)?);
        out.push(':');
        out.push_str(if pair[1].is_null() { "null" } else { text_arg(&pair[1])? });
    }
    out.push('}');
    Ok(out)
}

pub(super) fn constructor(
    op: sql_types::postgres::sql_json::SqlJson, returning: Oid, modifier:i32, args: &[ScalarValue],
) -> error::Result<ScalarValue> {
    use sql_types::postgres::sql_json::{JsonKind, SqlJson};
    use ::json::postgres::{unique_keys, validate};
    if !op.accepts_arity(args.len()) { return Err(sql_error::invalid_row()); }
    let binary = returning == Oid::JSONB;
    let duplicate = |key: Option<&str>| {
        let mut msg = "duplicate JSON object key value".to_owned();
        if let Some(key) = key {
            msg.push_str(": ");
            msg.push_str(key);
        }
        Diagnostic::error(SqlState::DUPLICATE_JSON_OBJECT_KEY_VALUE, msg)
    };
    let value = match op {
        SqlJson::Object { absent, unique } => {
            let mut seen = std::collections::HashSet::new();
            let mut fields = Vec::with_capacity(args.len());
            for pair in args.chunks_exact(2) {
                // An omitted pair still participates in the uniqueness check.
                if unique && !pair[0].is_null() {
                    let key = text_arg(&pair[0])?;
                    if !seen.insert(key) { return Err(duplicate((!binary).then_some(key)).into()); }
                }
                if !absent || !pair[1].is_null() || pair[0].is_null() {
                    fields.extend_from_slice(pair);
                }
            }
            build(&fields,true,binary)?
        }
        SqlJson::Array { absent: true } if args.iter().any(ScalarValue::is_null) => {
            let fields = args.iter().filter(|v| !v.is_null()).cloned().collect::<Vec<_>>();
            build(&fields,false,binary)?
        }
        SqlJson::Array { .. } => build(args,false,binary)?,
        SqlJson::Scalar | SqlJson::Aggregate { .. } => args[0].clone(),
        _ => {
            let raw = text_arg(&args[0])?;
            if raw.as_bytes().contains(&0) {
                return Err(Diagnostic::error(SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                    "invalid byte sequence for encoding \"UTF8\": 0x00").into());
            }
            if let SqlJson::Is { kind, unique, negated } = op {
                let first = raw.trim_start().as_bytes().first();
                let valid = match kind {
                    JsonKind::Object => first == Some(&b'{'),
                    JsonKind::Array => first == Some(&b'['),
                    JsonKind::Scalar => !matches!(first,Some(b'{'|b'[')),
                    JsonKind::Value => true,
                } && validate(raw).is_ok() && (!unique || unique_keys(raw).unwrap_or(false));
                return Ok(ScalarValue::boolean(valid != negated));
            }
            let value = physical_expr::postgres_input(raw.to_owned(), if binary { Oid::JSONB } else { Oid::JSON }, -1)?;
            if matches!(op,SqlJson::Parse { unique: true }) && !unique_keys(raw).map_err(|_| physical_expr::Error::InvalidText)? {
                return Err(duplicate(None).into());
            }
            value
        }
    };
    match returning {
        Oid::JSON | Oid::JSONB | Oid::TEXT => Ok(value),
        Oid::BYTEA => Ok(ScalarValue::binary(text_arg(&value)?.as_bytes().into())),
        _ => Ok(physical_expr::postgres_input(text_arg(&value)?.to_owned(), returning, modifier)?),
    }
}

pub(super) fn build(args: &[ScalarValue], object: bool, binary: bool) -> error::Result<ScalarValue> {
    if object && !args.len().is_multiple_of(2) {
        let mut error = Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            "argument list must have even number of elements");
        let name = if binary { "jsonb_build_object" } else { "json_build_object" };
        error.hint = Some(format!("The arguments of {name}() must consist of alternating keys and values."));
        return Err(error.into());
    }
    let mut out = String::from(if object { "{" } else { "[" });
    for (i, arg) in args.iter().enumerate() {
        let key = object && i % 2 == 0;
        if i != 0 {
            out.push_str(match (binary, object && !key) {
                (true, true) => ":",
                (true, false) => ",",
                (false, true) => " : ",
                (false, false) => ", ",
            });
        }
        if arg.is_null() {
            if key {
                if !binary {
                    return Err(Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED,
                        "null value not allowed for object key").into());
                }
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                    format!("argument {}: key must not be null", i + 1)).into());
            }
            out.push_str("null");
        } else {
            out.push_str(text_arg(arg)?);
        }
    }
    out.push(if object { '}' } else { ']' });
    Ok(physical_expr::postgres_input(out, if binary { Oid::JSONB } else { Oid::JSON }, -1)?)
}

impl Calls<'_> {
    pub(super) fn json_key(&self, value: &ScalarValue, ty: Oid) -> error::Result<String> {
        if !ty.is_builtin() || ty.array_element().is_some() || matches!(ty, Oid::RECORD | Oid::JSON | Oid::JSONB) {
            return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                "key value must be scalar, not array, composite, or json").into());
        }
        if ty == Oid::BOOL {
            return quote(&self.to_json(value, ty)?);
        }
        quote(&physical_expr::postgres_text(value, ty).map_err(|_| sql_error::invalid_row())?)
    }

    pub(in crate::session) fn to_json(&self, value: &ScalarValue, ty: Oid) -> error::Result<String> {
        json_value(Some(self.access), &self.clock, value, ty)
    }
}

pub(in crate::session) fn json_value(
    access: Option<&super::Access<'_>>, clock: &crate::StatementClock, value: &ScalarValue, ty: Oid,
) -> error::Result<String> {
    if value.is_null() {
        return Ok("null".to_owned());
    }
    let ty = if ty == Oid::ANYARRAY { value.array_type().unwrap_or(ty) } else { ty };
    if !ty.is_builtin() {
        if let Some(access) = access {
            let resolver = access.resolver()?;
            if resolver.is_enum(ty)? {
                let declaration = resolver.resolve_type(ty, -1, Oid::INVALID)?;
                return quote(value.view(&declaration).and_then(|v| v.named_enum_label()).map_err(|_| sql_error::invalid_row())?);
            }
        }
    }
    if ty == Oid::RECORD {
        if let Some(layout) = value.record_type() {
            return json_field(access, clock, layout.clone(), text_arg(value)?);
        }
    }
    if matches!(ty, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
        use values::{Temporal, TimestampTimeZone};
        let micros = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
        if let Some(infinity) = Temporal::timestamp_infinity(micros) {
            return quote(infinity);
        }
        let mut text = if ty == Oid::TIMESTAMPTZ {
            let offset = clock.offset_at_utc(sql_types::postgres::timestamp::unix_seconds(micros)).map_err(physical_expr::Error::from)?;
            let mut text = sql_types::postgres::DateStyle::Iso.timestamp(micros, Some((offset, ""))).ok_or_else(sql_error::invalid_row)?;
            if offset % 3600 == 0 { text.push_str(":00"); }
            text
        } else {
            sql_types::postgres::DateStyle::Iso.timestamp(micros, None).ok_or_else(sql_error::invalid_row)?
        };
        if let Some(at) = text.find(' ') { text.replace_range(at..at + 1, "T"); }
        return quote(&text);
    }
    let text = physical_expr::postgres_text(value, ty.as_builtin().unwrap_or(Oid::TEXT))
        .map_err(|_| sql_error::invalid_row())?;
    if let Some(layouts) = value.record_array_types().filter(|_| ty == Oid::RECORD_ARRAY) {
        let array = Array::parse(&text, Oid::TEXT_ARRAY).ok_or_else(sql_error::invalid_row)?;
        if array.elements.len() != layouts.len() { return Err(sql_error::invalid_row()); }
        let fields = array.elements.iter().zip(layouts).map(|(item, layout)| {
            match item {
                Some(item) => json_field(access, clock, layout.clone(), item),
                None => Ok("null".to_owned()),
            }
        }).collect::<error::Result<Vec<_>>>()?;
        return Ok(format!("[{}]", fields.join(",")));
    }
    json_field(access, clock,
        ty.as_builtin()
            .map(Oid::sql_type)
            .or_else(|| SqlType::opaque(ty, -1, Oid::INVALID))
            .ok_or_else(sql_error::invalid_row)?,
        &text,
    )
}

fn json_field(access: Option<&super::Access<'_>>, clock: &crate::StatementClock, ty: SqlType, text: &str) -> error::Result<String> {
    match ty.builtin() {
        Some(kind @ (Oid::REGCLASS | Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC
            | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY)) if access.is_some() => {
            let Ok(oid) = text.parse::<u32>() else { return quote(text) };
            quote(&access.ok_or_else(sql_error::unsupported)?.resolver()?.object_name(kind, catalog::Oid(oid))?)
        }
        Some(Oid::BOOL) => Ok(match text {
            "t" | "true" => "true",
            "f" | "false" => "false",
            _ => return Err(sql_error::invalid_row()),
        }
        .to_owned()),
        Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)
            if !matches!(text, "NaN" | "Infinity" | "-Infinity") =>
        {
            Ok(text.to_owned())
        }
        Some(Oid::JSON | Oid::JSONB) => Ok(text.to_owned()),
        Some(kind @ (Oid::TIMESTAMP | Oid::TIMESTAMPTZ)) => {
            let micros = values::array::timestamp_micros(text).ok_or_else(sql_error::invalid_row)?;
            json_value(access, clock, &ScalarValue::bigint(micros), kind)
        }
        Some(array) if array.array_element().is_some() => {
            let element = array.array_element().ok_or_else(sql_error::invalid_row)?;
            let items = Array::parse(text, array).ok_or_else(sql_error::invalid_row)?;
            let fields = items
                .elements
                .iter()
                .map(|v| match v {
                    None => Ok("null".to_owned()),
                    Some(value) => json_field(access, clock, element.sql_type(), value),
                })
                .collect::<error::Result<Vec<_>>>()?;
            // Dims are stored separately from the row-major element list.
            // Fold successive axes inward first, retaining nested arrays.
            let mut level = fields;
            for axis in items.dimensions.iter().rev() {
                let width = usize::try_from(axis.len).map_err(|_| sql_error::invalid_row())?;
                if width == 0 { return Ok("[]".to_owned()); }
                level = level.chunks(width).map(|chunk| format!("[{}]", chunk.join(","))).collect();
            }
            Ok(level.pop().unwrap_or_else(|| "[]".to_owned()))
        }
        Some(_) => quote(text),
        None => {
            let columns = if let Some(fields) = ty.record_fields() {
                fields.to_vec()
            } else {
                access.ok_or_else(sql_error::unsupported)?.resolver()?.composite_fields(ty.base_type().oid())?
            };
            let mut values = values::record::parse(text.as_bytes())
                .map_err(|_| sql_error::invalid_row())?;
            if columns.is_empty() && text == "()" {
                values.clear();
            }
            if columns.len() != values.len() {
                return Err(sql_error::invalid_row());
            }
            let fields = columns
                .into_iter()
                .zip(values)
                .map(|((name, ty), value)| {
                    let output = match value {
                        None => "null".to_owned(),
                        Some(bytes) => json_field(access, clock,
                            ty,
                            std::str::from_utf8(&bytes)
                                .map_err(|_| sql_error::invalid_row())?,
                        )?,
                    };
                    Ok(format!("{}:{output}", quote(&name)?))
                })
                .collect::<error::Result<Vec<_>>>()?;
            Ok(format!("{{{}}}", fields.join(",")))
        }
    }
}

pub(super) fn mutation_error(error: ::json::postgres::MutationError, scalar_message: &str) -> error::Error {
    use ::json::postgres::MutationError::*;
    match error {
        Scalar => Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, scalar_message.to_owned()).into(),
        ExistingKey => {
            let mut error = Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "cannot replace existing key");
            error.hint = Some("Try using the function jsonb_set to replace key value.".into());
            error.into()
        }
        ObjectIndex => Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            "cannot delete from object using integer index").into(),
        NullPath(index) => Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED,
            format!("path element at position {index} is null")).into(),
        InvalidIndex(index, value) => Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"path element at position {index} is not an integer: "{value}""#)).into(),
        InvalidDocument => sql_error::invalid_row(),
    }
}

pub(super) fn iterate(
    op: sql_types::postgres::routines::SessionFunction,
    input: &str,
) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>> + Send>, physical_expr::Error> {
    use super::system_view::text;
    use ::json::postgres::ObjectOutput;
    use sql_types::postgres::routines::SessionFunction::*;

    let invalid = |message: &str| physical_expr::Error::Function(Box::new(Diagnostic::error(
        SqlState::INVALID_PARAMETER_VALUE, message,
    )));
    let output = match op {
        JsonEach | JsonbEach => ObjectOutput::Jsonb,
        JsonEachText | JsonbEachText => ObjectOutput::Text,
        JsonObjectKeys | JsonbObjectKeys => ObjectOutput::Keys,
        JsonArrayElements | JsonArrayElementsText | JsonbArrayElements | JsonbArrayElementsText => {
            if !input.starts_with('[') {
                let object = input.starts_with('{');
                return Err(invalid(match op {
                    JsonArrayElements if object => "cannot call json_array_elements on a non-array",
                    JsonArrayElements => "cannot call json_array_elements on a scalar",
                    JsonArrayElementsText if object => "cannot call json_array_elements_text on a non-array",
                    JsonArrayElementsText => "cannot call json_array_elements_text on a scalar",
                    _ if object => "cannot extract elements from an object",
                    _ => "cannot extract elements from a scalar",
                }));
            }
            let as_text = matches!(op, JsonArrayElementsText | JsonbArrayElementsText);
            let rows = ::json::postgres::array_entries(input, as_text).map_err(|_| physical_expr::Error::InvalidText)?;
            return Ok(Box::new(rows.into_iter().map(|item| {
                vec![item.as_deref().map_or(ScalarValue::NULL, text)]
            })));
        }
        _ => return Err(physical_expr::Error::InvalidProgram),
    };
    if !input.starts_with('{') {
        let array = input.starts_with('[');
        return Err(invalid(match op {
            JsonbEach => "cannot call jsonb_each on a non-object",
            JsonbEachText => "cannot call jsonb_each_text on a non-object",
            JsonObjectKeys if array => "cannot call json_object_keys on an array",
            JsonObjectKeys => "cannot call json_object_keys on a scalar",
            JsonbObjectKeys if array => "cannot call jsonb_object_keys on an array",
            JsonbObjectKeys => "cannot call jsonb_object_keys on a scalar",
            _ if array => "cannot deconstruct an array as an object",
            _ => "cannot deconstruct a scalar",
        }));
    }
    let keys = matches!(output, ObjectOutput::Keys);
    let fields = ::json::postgres::object_entries(input, output).map_err(|_| physical_expr::Error::InvalidText)?;
    Ok(Box::new(fields.into_iter().map(move |(key, value)| {
        let mut row = vec![text(&key)];
        if !keys { row.push(value.as_deref().map_or(ScalarValue::NULL, text)); }
        row
    })))
}

pub(super) fn edit_path(
    op: sql_types::postgres::routines::SessionFunction,
    args: &[ScalarValue],
) -> error::Result<ScalarValue> {
    use super::system_view::text;
    use sql_types::postgres::routines::SessionFunction::*;
    let [document, path, rest @ ..] = args else { return Err(sql_error::invalid_row()) };
    if document.is_null() || path.is_null() { return Ok(ScalarValue::NULL); }
    let input = text_arg(document)?;
    let path = Array::parse(text_arg(path)?, Oid::TEXT_ARRAY).ok_or_else(sql_error::invalid_row)?;
    if path.dimensions.len() > 1 {
        return Err(Diagnostic::error(SqlState::ARRAY_SUBSCRIPT_ERROR, "wrong number of array subscripts").into());
    }
    let delete = || ::json::postgres::delete_path(input, &path.elements)
        .map(text).map_err(|e| mutation_error(e, "cannot delete path in scalar"));
    if matches!(op, JsonbDeletePath) { return delete(); }

    let [value, flag, options @ ..] = rest else { return Err(sql_error::invalid_row()) };
    let Some(flag) = flag.as_i64().map_err(physical_expr::Error::from)? else { return Ok(ScalarValue::NULL) };
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
        r#"null_value_treatment must be "delete_key", "return_target", "use_json_null", or "raise_exception""#);
    let value = if matches!(op, JsonbSetLax) {
        let [option] = options else { return Err(sql_error::invalid_row()) };
        if option.is_null() { return Err(invalid().into()); }
        if value.is_null() {
            match text_arg(option)? {
                "raise_exception" => {
                    let mut d = Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED, "JSON value must not be null");
                    d.detail = Some(r#"Exception was raised because null_value_treatment is "raise_exception"."#.into());
                    d.hint = Some("To avoid, either change the null_value_treatment argument or ensure that an SQL NULL is not passed.".into());
                    return Err(d.into());
                }
                "delete_key" => return delete(),
                "return_target" => return Ok(document.clone()),
                "use_json_null" => "null",
                _ => return Err(invalid().into()),
            }
        } else { text_arg(value)? }
    } else { text_arg(value)? };
    let updated = if matches!(op, JsonbInsert) {
        ::json::postgres::insert_path(input, &path.elements, value, flag != 0)
    } else {
        ::json::postgres::set_path(input, &path.elements, value, flag != 0)
    };
    updated.map(text).map_err(|e| mutation_error(e, "cannot set path in scalar"))
}
