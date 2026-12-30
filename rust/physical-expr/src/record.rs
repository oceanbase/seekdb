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

//! PostgreSQL record text I/O. An empty field is NULL. A quoted empty
//! string is a non-NULL field. Types come from the snapshot's descriptor.
use super::{postgres, Error, ScalarValue};
use sql_types::{postgres::Comparison, Oid, SqlType};

pub fn check_stored(bytes: &[u8]) -> Result<(), Error> {
    if let Some(change) = values::record::LayoutChange::read(bytes) {
        let report = sql_error::datum_version_report().with_log_detail(format!(
            "record {} attribute {} was stored with type {}, current type at insertion was {}",
            change.record.0, change.attribute, change.prior.0, change.current.0
        ));
        return Err(Error::Function(Box::new(report)));
    }
    values::record::LayoutChange::check(bytes).map_err(Error::from)
}

fn parse(bytes: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    check_stored(bytes)?;
    values::record::parse(bytes).map_err(|_| Error::InvalidText)
}

/// SQL row null tests look only at the immediate fields. A mixture
/// of null and nonnull fields satisfies neither predicate.
pub(super) fn null_test(bytes: Option<&[u8]>, negated: bool, row_width: Option<usize>) -> Result<bool, Error> {
    let Some(bytes) = bytes else { return Ok(!negated) };
    // Both an empty record and a single NULL field are encoded as "()".
    if row_width == Some(0) && bytes == b"()" {
        return Ok(true);
    }
    Ok(parse(bytes)?.iter().all(|field| field.is_some() == negated))
}

fn decode(bytes: Option<Vec<u8>>, ty: SqlType) -> Result<ScalarValue, Error> {
    let Some(bytes) = bytes else {
        return Ok(ScalarValue::NULL);
    };
    let s = String::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let ty = ty.base_type();
    // A composite array uses array quoting around each record. Decoding
    // the entire array as a single composite loses that outer layer.
    if ty.record_element().is_some() || ty.oid() == Oid::RECORD_ARRAY {
        return Ok(postgres::text(s));
    }
    if ty.oid() == Oid::RECORD {
        parse(s.as_bytes())?;
        return Ok(postgres::text(s));
    }
    if let Some(members) = ty.enum_array_members() {
        // Record fields carry labels. Restore member IDs for array operations.
        let mut array = sql_types::postgres::Array::parse(&s, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
        for item in array.elements.iter_mut().flatten() {
            *item = members.oid(item).ok_or(Error::InvalidText)?.0.to_string();
        }
        return Ok(postgres::text(array.to_string()));
    }
    if let Some(members) = ty.enum_members() {
        let oid = members.oid(&s).ok_or(Error::InvalidText)?;
        return Ok(ScalarValue::named_enum(ty, oid)?);
    }
    let Some(target) = ty.builtin() else {
        parse(s.as_bytes())?;
        return Ok(postgres::text(s));
    };
    if matches!(target, Oid::VARCHAR | Oid::BPCHAR)
        && ty.typmod() >= 4
        && s.chars().count() > (ty.typmod() - 4) as usize
    {
        return Err(Error::ValueTooLong);
    }
    postgres::input(s, target, ty.typmod())
}

// A version check belongs to the field that is actually compared.
// Earlier unequal fields and NULL pairs can settle the result first.
#[derive(Default)]
struct ComparisonLayouts<'a> {
    left: &'a [values::record::FieldDescriptor],
    right: &'a [values::record::FieldDescriptor],
    path: Vec<usize>,
}

impl ComparisonLayouts<'_> {
    fn anonymous(
        &mut self,
        left: &[u8],
        right: &[u8],
        fields: &[(String, SqlType)],
    ) -> Result<std::cmp::Ordering, Error> {
        compare_fields(left, right, fields.iter().map(|(_, ty)| ty), self)
    }

    fn check(&self, ty: &SqlType) -> Result<(), Error> {
        let ty = ty.base_type();
        if !ty.is_composite() && ty.record_element().is_none() {
            return Ok(());
        }
        if self.left.iter().chain(self.right).any(|field| {
            field.version_mismatch && field.path.starts_with(&self.path)
        }) {
            return Err(values::Error::DatumVersionMismatch.into());
        }
        Ok(())
    }
}

pub(super) fn anonymous_order(
    left: &[u8],
    right: &[u8],
    fields: &[(String, SqlType)],
    lhs: &[values::record::FieldDescriptor],
    rhs: &[values::record::FieldDescriptor],
) -> Result<std::cmp::Ordering, Error> {
    let mut layouts = ComparisonLayouts { left: lhs, right: rhs, path: Vec::new() };
    layouts.anonymous(left, right, fields)
}

/// Record equality and ordering use each field's SQL semantics. Within
/// a non-null record, NULLs sort after non-NULL fields and tie each other.
pub(super) fn field_order<'a>(
    left: &[u8],
    right: &[u8],
    types: impl ExactSizeIterator<Item = &'a SqlType>,
) -> Result<std::cmp::Ordering, Error> {
    compare_fields(left, right, types, &mut ComparisonLayouts::default())
}

fn compare_fields<'a>(
    left: &[u8],
    right: &[u8],
    types: impl ExactSizeIterator<Item = &'a SqlType>,
    layouts: &mut ComparisonLayouts<'_>,
) -> Result<std::cmp::Ordering, Error> {
    let left = parse(left)?;
    let right = parse(right)?;
    if left.len() != types.len() || right.len() != types.len() {
        return Err(Error::InvalidText);
    }
    let tracked = !layouts.left.is_empty() || !layouts.right.is_empty();
    for (index, ((a, b), ty)) in left.into_iter().zip(right).zip(types).enumerate() {
        if tracked {
            layouts.path.push(index);
        }
        // Nested anonymous records carry their field types in the
        // expression descriptor. Comparing their rendered text would
        // lose the type's equality rules and null semantics.
        let order = if let (Some(fields), Some(a), Some(b)) = (ty.record_fields(), &a, &b) {
            layouts.anonymous(a, b, fields)?
        } else {
            if tracked && a.is_some() && b.is_some() {
                layouts.check(ty)?;
            }
            let lhs = decode(a, ty.clone())?;
            let rhs = decode(b, ty.clone())?;
            super::compare_for_ordering(lhs.view(ty)?, rhs.view(ty)?, super::NullOrder::Last)?
        };
        if tracked {
            layouts.path.pop();
        }
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(std::cmp::Ordering::Equal)
}

// Inverse of construct: only descriptors belonging to the selected
// field follow it. A descriptor at the root applies to the whole subtree.
fn decode_field(
    parent: &ScalarValue,
    slot: usize,
    bytes: Option<Vec<u8>>,
    ty: SqlType,
) -> Result<ScalarValue, Error> {
    let base = ty.base_type();
    if bytes.is_none() || parent.nested_records().is_empty()
        || !(base.oid() == Oid::RECORD || base.is_composite() || base.record_element().is_some())
    {
        return decode(bytes, ty);
    }
    let nested = parent.nested_records().iter().filter_map(|field| {
        let path = match field.path.split_first() {
            Some((&index, tail)) if index == slot => tail.to_vec(),
            Some(_) => return None,
            None => Vec::new(),
        };
        Some(values::record::FieldDescriptor {
            path,
            descriptor: field.descriptor.clone(),
            version_mismatch: field.version_mismatch,
        })
    }).collect::<Vec<_>>();
    let value = decode(bytes, ty)?;
    if nested.is_empty() {
        Ok(value)
    } else {
        Ok(value.with_nested_records(nested.into_boxed_slice())?)
    }
}

pub fn expand(value: &ScalarValue, types: Vec<SqlType>) -> Result<Vec<ScalarValue>, Error> {
    if value.is_null() {
        return Ok(vec![ScalarValue::NULL; types.len()]);
    }
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let fields = parse(bytes)?;
    if fields.len() != types.len() {
        return Err(Error::InvalidText);
    }
    fields.into_iter().zip(types).enumerate()
        .map(|(slot, (raw, ty))| decode_field(value, slot, raw, ty))
        .collect()
}

pub fn field(value: ScalarValue, slot: usize, ty: SqlType) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    decode_field(
        &value,
        slot,
        parse(bytes)?
            .into_iter()
            .nth(slot)
            .ok_or(Error::InvalidText)?,
        ty,
    )
}

/// Evaluate all expressions against the original tuple, but apply edits
/// in source order. A later path may traverse a record created by an
/// earlier one. Unwind iteratively even for deeply nested SQL targets.
pub fn assign<E>(
    base: &ScalarValue,
    changes: &[sql_types::postgres::PartialAssignment<E>],
    max_bytes: usize,
    evaluate: impl Fn(&E) -> Result<ScalarValue, Error>,
) -> Result<ScalarValue, Error> {
    use sql_types::postgres::AssignmentStep::{Element, Field, Jsonb, Subscripts};
    if let Some([Element { array, .. }]) = changes.first().map(|c| c.path.as_slice()) {
        if changes.iter().all(|c| matches!(c.path.as_slice(), [Element { array: ty, .. }] if ty == array)) {
            let edits = changes.iter().map(|change| {
                let Element { index, .. } = &change.path[0] else { return Err(Error::InvalidProgram) };
                Ok((evaluate(index)?, evaluate(&change.value)?))
            });
            return postgres::assign_array_1d(base, *array, max_bytes, edits);
        }
    }

    enum Parent<'a> {
        Record(Vec<ScalarValue>, &'a [SqlType], usize),
        Array(ScalarValue, Oid, ScalarValue),
        Jsonb(ScalarValue, Vec<ScalarValue>),
        Subscripts(ScalarValue, Oid, sql_types::postgres::ArraySubscripts, Vec<i64>),
    }
    let mut current = base.clone();
    let mut parents = Vec::new();
    for change in changes {
        for (level, step) in change.path.iter().enumerate() {
            match step {
                Field { slot, fields } => {
                    let mut values = if let Some(bytes) = current.as_bytes()? {
                        let fields_text = parse(bytes)?;
                        if fields_text.len() != fields.len() { return Err(Error::InvalidText); }
                        fields_text.into_iter().zip(fields).map(|(raw, ty)| {
                            decode(raw, ty.base_type().clone())
                        }).collect::<Result<Vec<_>, _>>()?
                    } else {
                        vec![ScalarValue::NULL; fields.len()]
                    };
                    let field = values.get_mut(*slot).ok_or(Error::InvalidProgram)?;
                    current = std::mem::replace(field, ScalarValue::NULL);
                    parents.push(Parent::Record(values, fields, *slot));
                }
                Jsonb { bounds } => {
                    let keys = bounds.iter().map(&evaluate).collect::<Result<Vec<_>, _>>()?;
                    parents.push(Parent::Jsonb(current, keys));
                    current = ScalarValue::NULL;
                }
                Subscripts { array, spec, bounds } => {
                    let mut keys = Vec::with_capacity(bounds.len());
                    for bound in bounds {
                        let key = evaluate(bound)?.as_i64()?.ok_or_else(|| {
                            Error::Function(Box::new(sql_error::Diagnostic::error(
                                sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                "array subscript in assignment must not be null",
                            )))
                        })?;
                        keys.push(key);
                    }
                    let child = if level + 1 == change.path.len() {
                        ScalarValue::NULL
                    } else {
                        crate::subscript::read(&current,*array,spec,&keys)?
                    };
                    parents.push(Parent::Subscripts(current,*array,*spec,keys));
                    current=child;
                }
                Element { array, index } => {
                    let key = evaluate(index)?;
                    let child = if level + 1 == change.path.len() {
                        ScalarValue::NULL
                    } else {
                        postgres::array_access(*array, &current, &key, false)?
                    };
                    parents.push(Parent::Array(current, *array, key));
                    current = child;
                }
            }
        }
        current = evaluate(&change.value)?;
        while let Some(parent) = parents.pop() {
            current = match parent {
                Parent::Record(mut values, fields, slot) => {
                    values[slot] = current;
                    construct(values, fields)?
                }
                Parent::Jsonb(base, keys) =>
                    crate::json_subscript::assign(&base, &keys, &current, max_bytes)?,
                Parent::Subscripts(base, array, spec, keys) =>
                    crate::subscript::assign(&base, array, &spec, &keys, current, max_bytes)?,
                Parent::Array(value, array, key) => postgres::assign_array_1d(
                    &value, array, max_bytes, std::iter::once(Ok((key, current))),
                )?,
            };
        }
    }
    Ok(current)
}

pub fn normalize<E: From<Error>>(
    value: &ScalarValue,
    types: &[SqlType],
    input: Option<&sql_function::FunctionContext<'_>>,
    mut check: impl FnMut(Oid, &ScalarValue) -> Result<(), E>,
) -> Result<ScalarValue, E> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let bytes = value.as_bytes().map_err(Error::from)?.ok_or(Error::TypeMismatch)?;
    if types.is_empty() && bytes == b"()" {
        return Ok(value.clone());
    }
    let fields = parse(bytes)?;
    if fields.len() != types.len() {
        return Err(Error::InvalidText.into());
    }
    let mut values = Vec::with_capacity(types.len());
    for (field, ty) in fields.into_iter().zip(types) {
        // Only record_in receives external text. Writes and routine results
        // already contain UTC bounds. Use the same base codec as record_out.
        let value = match (input, field) {
            (Some(ctx), Some(bytes)) if ty.text_output_oid().is_calendar_range_or_array() => {
                let raw = String::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
                sql_function::conversion::input_value(Some(ctx), raw, &ty.text_output_oid().sql_type())
                    .map_err(Error::from)?
            }
            (_, field) => decode(field, ty.clone())?,
        };
        if ty.is_domain() {
            check(ty.oid(), &value)?;
        }
        values.push(value);
    }
    Ok(construct(values, types)?)
}

pub fn construct(values: Vec<ScalarValue>, types: &[SqlType]) -> Result<ScalarValue, Error> {
    let mut result = vec![b'('];
    let mut nested = Vec::new();
    for (i, (v, ty)) in values.iter().zip(types).enumerate() {
        if i != 0 {
            result.push(b',')
        }
        if v.is_null() {
            continue;
        }
        let ty = ty.base_type();
        // Constructing an enclosing row only forwards its fields.
        for field in v.nested_records() {
            let mut path = Vec::with_capacity(field.path.len() + 1);
            path.push(i);
            path.extend_from_slice(&field.path);
            nested.push(values::record::FieldDescriptor {
                path,
                descriptor: field.descriptor.clone(),
                version_mismatch: field.version_mismatch,
            });
        }
        if ty.is_named_enum() {
            values::record::append(&mut result, v.view(ty)?.named_enum_label()?.as_bytes());
        } else if ty.enum_element().is_some() {
            let raw = std::str::from_utf8(v.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            let labels = ty.enum_array_text(raw).ok_or(Error::InvalidText)?;
            values::record::append(&mut result, labels.as_bytes());
        } else {
            let text = postgres::type_output(v, ty.builtin().unwrap_or(Oid::TEXT))?;
            values::record::append(&mut result, text.as_bytes());
        }
    }
    result.push(b')');
    let row = postgres::text(String::from_utf8(result).map_err(|_| Error::InvalidText)?);
    if nested.is_empty() {
        Ok(row)
    } else {
        Ok(row.with_nested_records(nested.into_boxed_slice())?)
    }
}

/// Row ordering stops at the first unequal pair, including an indeterminate
/// pair. Equality can still be disproved by a later pair after a NULL.
pub(super) fn compare<'a, T>(
    operator: Comparison,
    left: &'a [T],
    right: &'a [T],
    evaluate: impl Fn(&'a T) -> Result<super::evaluate::EvalValue<'a>, Error>,
) -> Result<ScalarValue, Error> {
    use values::Truth;
    use std::cmp::Ordering;
    if left.len() != right.len() {
        return Err(Error::TypeMismatch);
    }
    let mut unknown = false;
    for (l, r) in left.iter().zip(right) {
        let left = evaluate(l)?;
        let a = left.view()?;
        let right = evaluate(r)?;
        let b = right.view()?;
        if a.is_null() || b.is_null() {
            match operator {
                Comparison::Eq | Comparison::Ne => unknown = true,
                Comparison::NullSafeEq if a.is_null() != b.is_null() => return Ok(Truth::from(false).into()),
                Comparison::NullSafeEq => {}
                _ => return Ok(Truth::Unknown.into()),
            }
            continue;
        }
        let lhs = left.nested_records();
        let rhs = right.nested_records();
        let order = match (a, b) {
            (values::ScalarValueView::Text { bytes: x, declaration, .. },
             values::ScalarValueView::Text { bytes: y, .. })
                if (!lhs.is_empty() || !rhs.is_empty()) && declaration.record_fields().is_some() =>
            {
                let fields = declaration.record_fields().ok_or(Error::InvalidProgram)?;
                anonymous_order(x, y, fields, lhs, rhs)?
            }
            _ => {
                left.check_record_output()?;
                right.check_record_output()?;
                super::evaluate::compare_choice(a, b, None)?
            }
        };
        if order != Ordering::Equal {
            return Ok(Truth::from(operator.test(order)).into());
        }
    }
    Ok(if unknown { Truth::Unknown } else { Truth::from(operator.test(Ordering::Equal)) }.into())
}

/// A stored row check can render an input record without opening a nested
/// session. Its descriptor belongs to the same catalog snapshot as the call.
pub fn json(bytes: &[u8], fields: &[(String, Oid)]) -> Result<String, Error> {
    let mut values = parse(bytes)?;
    if fields.is_empty() && bytes == b"()" { values.clear(); }
    if fields.len() != values.len() { return Err(Error::InvalidText); }
    let mut output = vec![b'{'];
    for (i, ((name, ty), value)) in fields.iter().zip(values).enumerate() {
        if i != 0 { output.push(b','); }
        json::format::append_string(name.as_bytes(), true, &mut output);
        output.push(b':');
        if let Some(value) = value {
            append_json(&mut output, *ty, &value)?;
        } else {
            output.extend_from_slice(b"null");
        }
    }
    output.push(b'}');
    String::from_utf8(output).map_err(|_| Error::InvalidText)
}

fn append_json(out: &mut Vec<u8>, ty: Oid, value: &[u8]) -> Result<(), Error> {
    match ty {
        Oid::BOOL => out.extend_from_slice(match value {
            b"t" | b"true" => b"true", b"f" | b"false" => b"false", _ => return Err(Error::InvalidText),
        }),
        Oid::JSON | Oid::JSONB => out.extend_from_slice(value),
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::FLOAT4 | Oid::FLOAT8 | Oid::NUMERIC
            if !matches!(value, b"NaN" | b"Infinity" | b"-Infinity") => out.extend_from_slice(value),
        _ if ty.array_element().is_some() => {
            let items = sql_types::postgres::Array::parse(std::str::from_utf8(value).map_err(|_| Error::InvalidText)?, ty)
                .ok_or(Error::InvalidText)?;
            out.push(b'[');
            for (i, item) in items.elements.iter().enumerate() {
                if i != 0 { out.push(b','); }
                if let Some(item) = item {
                    append_json(out, ty.array_element().ok_or(Error::InvalidText)?, item.as_bytes())?;
                } else {
                    out.extend_from_slice(b"null");
                }
            }
            out.push(b']');
        }
        _ => json::format::append_string(value, true, out),
    }
    Ok(())
}

pub fn image_order(
    left: &[u8], right: &[u8], fields: &[(String, SqlType)],
) -> Result<std::cmp::Ordering, Error> {
    Ok(sql_function::record_image_order(
        left,
        right,
        fields.iter().map(|(_, ty)| ty),
    )?)
}

/// Anonymous composite input requires a descriptor, but empty arrays
/// and arrays containing only NULLs require no record input calls.
pub fn anonymous_array_input(text: &str) -> Result<ScalarValue, Error> {
    let array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
    if array.elements.iter().any(Option::is_some) {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "input of anonymous composite types is not implemented",
        ))));
    }
    if array.dimensions.len() > 1 || array.lower() != 1 {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "anonymous record arrays require one dimension starting at 1",
        ))));
    }
    let layouts = vec![Oid::RECORD.sql_type(); array.elements.len()];
    Ok(ScalarValue::record_array(array.to_string().into_bytes().into(), layouts))
}

/// Compare one-dimensional arrays of anonymous records with element
/// descriptors. A path sorts before all of its proper extensions.
pub fn array_order(
    left: (&ScalarValue, &[SqlType]), right: (&ScalarValue, &[SqlType]),
) -> Result<std::cmp::Ordering, Error> {
    use std::cmp::Ordering;
    let elements = |(value, types): (&ScalarValue, &[SqlType])| {
        let text = std::str::from_utf8(value.as_bytes()?.ok_or(Error::InvalidText)?)
            .map_err(|_| Error::InvalidText)?;
        sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
            .filter(|a| a.elements.len() == types.len() && a.dimensions.len() <= 1)
            .map(|a| a.elements).ok_or(Error::InvalidText)
    };
    let a = elements(left)?;
    let b = elements(right)?;
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        let order = match (x, y) {
            (Some(x), Some(y)) => {
                let fields = left.1[i].record_fields().ok_or(Error::TypeMismatch)?;
                let others = right.1[i].record_fields().ok_or(Error::TypeMismatch)?;
                if !fields.iter().map(|f| f.1.oid()).eq(others.iter().map(|f| f.1.oid())) {
                    return Err(Error::TypeMismatch);
                }
                field_order(x.as_bytes(), y.as_bytes(), fields.iter().map(|f| &f.1))?
            }
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
        };
        if !order.is_eq() { return Ok(order); }
    }
    Ok(a.len().cmp(&b.len()))
}
