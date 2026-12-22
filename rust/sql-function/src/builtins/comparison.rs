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

use crate::{FunctionCall, FunctionError};
use charset::TextCollation;
use sql_types::{
    postgres::{Array, Comparison},
    Oid,
};
use values::ScalarValue;

fn compare(call: &FunctionCall<'_>, operation: Comparison) -> Result<ScalarValue, FunctionError> {
    let left = call.view(0)?;
    let right = call.view(1)?;
    let order = match call.input_collation() {
        None => left.compare(right)?,
        Some(Oid::C_COLLATION | Oid::DEFAULT_COLLATION) => {
            left.compare_text(right, TextCollation::C)?
        }
        Some(_) => return Err(FunctionError::TypeMismatch),
    };
    Ok(ScalarValue::boolean(operation.test(order)))
}

pub(crate) fn array_eq(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    array_equality(call, false)
}

pub(crate) fn array_ne(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    array_equality(call, true)
}

fn array_equality(call: &FunctionCall<'_>, negate: bool) -> Result<ScalarValue, FunctionError> {
    let ty = call.argument_type(0)?.base_type().oid();
    let Some(element @ (Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)) = ty.array_element() else {
        return compare(
            call,
            if negate {
                Comparison::Ne
            } else {
                Comparison::Eq
            },
        );
    };
    let parse = |i| Array::parse(&call.text(i)?, ty).ok_or(FunctionError::InvalidText);
    let left = parse(0)?;
    let right = parse(1)?;
    let equal = left.dimensions == right.dimensions
        && left.elements.iter().zip(&right.elements).all(|(a, b)| {
            a.as_deref().map(|s| Array::element_key(element, s))
                == b.as_deref().map(|s| Array::element_key(element, s))
        });
    Ok(ScalarValue::boolean(equal != negate))
}

macro_rules! comparisons {
    ($($name:ident => $operation:ident),+ $(,)?) => {
        $(
            pub(crate) fn $name(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
                compare(call, Comparison::$operation)
            }
        )+
    };
}

comparisons!(eq => Eq, ne => Ne, lt => Lt, le => Le, gt => Gt, ge => Ge);
