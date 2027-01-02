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

//! Cached and linear membership share SQL equality and NULL semantics.
use super::Error;
use sql_types::{postgres::Array, Oid};
use values::ScalarValue;

/// Bound array arguments are stable across the rows of one execution.
/// Keep the index out of the plan so rebinding cannot reuse an earlier set.
#[derive(Default)]
pub struct ArrayMembership {
    entries: std::cell::RefCell<std::collections::HashMap<usize, Members>>,
}

struct Members {
    source: ScalarValue,
    ty: Oid,
    keys: std::collections::HashSet<String>,
    has_null: bool,
}

impl ArrayMembership {
    pub fn lookup(
        &self,
        slot: usize,
        ty: Oid,
        array: &ScalarValue,
        key: &ScalarValue,
    ) -> Result<ScalarValue, Error> {
        let Some(bytes) = array.as_bytes()? else {
            return Ok(ScalarValue::NULL);
        };
        let mut entries = self.entries.borrow_mut();
        // A nested execution can use the same slot with different parameters.
        // Retaining the source also keeps shared byte storage alive.
        let matches = entries.get(&slot).is_some_and(|entry| {
            entry.ty == ty
                && entry
                    .source
                    .as_bytes()
                    .ok()
                    .flatten()
                    .is_some_and(|old| std::ptr::eq(old, bytes) || old == bytes)
        });
        if !matches {
            let values = super::parse(bytes, ty)?.elements;
            let has_null = values.iter().any(Option::is_none);
            let element = ty.array_element().ok_or(Error::InvalidProgram)?;
            let keys = values
                .into_iter()
                .flatten()
                .map(|value| {
                    let key = Array::element_key(element, &value);
                    if key == value {
                        value
                    } else {
                        key.to_owned()
                    }
                })
                .collect();
            entries.insert(
                slot,
                Members {
                    source: array.clone(),
                    ty,
                    keys,
                    has_null,
                },
            );
        }
        let set = &entries[&slot];
        membership_result(
            ty,
            key,
            set.keys.is_empty() && !set.has_null,
            set.has_null,
            |item| set.keys.contains(item),
        )
    }
}

fn membership_result(
    ty: Oid,
    key: &ScalarValue,
    empty: bool,
    has_null: bool,
    contains: impl FnOnce(&str) -> bool,
) -> Result<ScalarValue, Error> {
    if empty {
        return Ok(ScalarValue::boolean(false));
    }
    if key.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    // For numeric = ANY(integer[]), equality promotes the array elements
    // to numeric. Only an exact integer can match a key in the cached set.
    let matched = match (element, key.as_decimal()) {
        (Oid::INT2 | Oid::INT4 | Oid::INT8, Ok(Some(value))) => value
            .truncated_coefficient_i64(0)
            .filter(|n| {
                value
                    .compare(&values::Decimal::from_integer((*n).into()))
                    .is_eq()
            })
            .is_some_and(|n| contains(&n.to_string())),
        _ => contains(Array::element_key(
            element,
            &crate::conversion::postgres_text(key, element)?,
        )),
    };
    Ok(if matched {
        ScalarValue::boolean(true)
    } else if has_null {
        ScalarValue::NULL
    } else {
        ScalarValue::boolean(false)
    })
}

pub fn array_contains(
    ty: Oid,
    array: &ScalarValue,
    key: &ScalarValue,
) -> Result<ScalarValue, Error> {
    let Some(bytes) = array.as_bytes()? else {
        return Ok(ScalarValue::NULL);
    };
    let values = super::parse(bytes, ty)?.elements;
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    membership_result(
        ty,
        key,
        values.is_empty(),
        values.iter().any(Option::is_none),
        |needle| {
            values
                .iter()
                .flatten()
                .any(|item| Array::element_key(element, item) == needle)
        },
    )
}
