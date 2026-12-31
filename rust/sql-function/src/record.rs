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

//! Comparisons decode only fields reached in lexicographic order.
use crate::{builtins::cast::text, conversion::postgres_input, FunctionError as Error};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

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

pub fn parse(bytes: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    check_stored(bytes)?;
    values::record::parse(bytes).map_err(|_| Error::InvalidText)
}

pub fn decode(bytes: Option<Vec<u8>>, ty: SqlType) -> Result<ScalarValue, Error> {
    let Some(bytes) = bytes else {
        return Ok(ScalarValue::NULL);
    };
    let s = charset::decode_utf8_owned(bytes).map_err(|_| Error::InvalidText)?;
    let ty = ty.base_type();
    // A composite array uses array quoting around each record. Decoding
    // the entire array as a single composite loses that outer layer.
    if ty.record_element().is_some() || ty.oid() == Oid::RECORD_ARRAY {
        return Ok(text(s));
    }
    if ty.oid() == Oid::RECORD {
        parse(s.as_bytes())?;
        return Ok(text(s));
    }
    if let Some(members) = ty.enum_array_members() {
        // Record fields carry labels. Restore member IDs for array operations.
        let mut array =
            sql_types::postgres::Array::parse(&s, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
        for item in array.elements.iter_mut().flatten() {
            *item = members.oid(item).ok_or(Error::InvalidText)?.0.to_string();
        }
        return Ok(text(array.to_string()));
    }
    if let Some(members) = ty.enum_members() {
        let oid = members.oid(&s).ok_or(Error::InvalidText)?;
        return Ok(ScalarValue::named_enum(ty, oid)?);
    }
    let Some(target) = ty.builtin() else {
        parse(s.as_bytes())?;
        return Ok(text(s));
    };
    if matches!(target, Oid::VARCHAR | Oid::BPCHAR)
        && ty.typmod() >= 4
        && s.chars().count() > (ty.typmod() - 4) as usize
    {
        return Err(Error::ValueTooLong);
    }
    postgres_input(s, target, ty.typmod())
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
        if self
            .left
            .iter()
            .chain(self.right)
            .any(|field| field.version_mismatch && field.path.starts_with(&self.path))
        {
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
    let mut layouts = ComparisonLayouts {
        left: lhs,
        right: rhs,
        path: Vec::new(),
    };
    layouts.anonymous(left, right, fields)
}

/// Record equality and ordering use each field's SQL semantics. Within
/// a non-null record, NULLs sort after non-NULL fields and tie each other.
pub fn field_order<'a>(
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
            super::compare_for_ordering(lhs.view(ty)?, rhs.view(ty)?, values::NullOrder::Last)?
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

/// Compare one-dimensional arrays of anonymous records with element
/// descriptors. A path sorts before all of its proper extensions.
pub(crate) fn array_order(
    left: (&ScalarValue, &[SqlType]),
    right: (&ScalarValue, &[SqlType]),
) -> Result<std::cmp::Ordering, Error> {
    use std::cmp::Ordering;
    let elements = |(value, types): (&ScalarValue, &[SqlType])| {
        let text = charset::decode_utf8(value.as_bytes()?.ok_or(Error::InvalidText)?)
            .map_err(|_| Error::InvalidText)?;
        sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
            .filter(|a| a.elements.len() == types.len() && a.dimensions.len() <= 1)
            .map(|a| a.elements)
            .ok_or(Error::InvalidText)
    };
    let a = elements(left)?;
    let b = elements(right)?;
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        let order = match (x, y) {
            (Some(x), Some(y)) => {
                let fields = left.1[i].record_fields().ok_or(Error::TypeMismatch)?;
                let others = right.1[i].record_fields().ok_or(Error::TypeMismatch)?;
                if !fields
                    .iter()
                    .map(|f| f.1.oid())
                    .eq(others.iter().map(|f| f.1.oid()))
                {
                    return Err(Error::TypeMismatch);
                }
                field_order(x.as_bytes(), y.as_bytes(), fields.iter().map(|f| &f.1))?
            }
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
        };
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(a.len().cmp(&b.len()))
}

pub fn construct(values: &[ScalarValue], types: &[SqlType]) -> Result<ScalarValue, Error> {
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
            let raw = charset::decode_utf8(v.as_bytes()?.ok_or(Error::TypeMismatch)?)
                .map_err(|_| Error::InvalidText)?;
            let labels = ty.enum_array_text(raw).ok_or(Error::InvalidText)?;
            values::record::append(&mut result, labels.as_bytes());
        } else {
            let text = values::text_output::type_output(v, ty.builtin().unwrap_or(Oid::TEXT))?;
            values::record::append(&mut result, text.as_bytes());
        }
    }
    result.push(b')');
    let row = text(charset::decode_utf8_owned(result).map_err(|_| Error::InvalidText)?);
    if nested.is_empty() {
        Ok(row)
    } else {
        Ok(row.with_nested_records(nested.into_boxed_slice())?)
    }
}
