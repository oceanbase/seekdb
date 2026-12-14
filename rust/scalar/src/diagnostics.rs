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

use crate::{Error, FloatingOperation};

fn scientific_operand(value: f64) -> String {
    let text = format!("{value:.6e}");
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let exponent: i16 = exponent.parse().expect("f64 exponent fits in i16");
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
}

pub fn overflow_details(error: Error) -> Option<(&'static str, String)> {
    let (type_name, operands) = match error {
        Error::Overflow {
            operation,
            left,
            right,
        } => {
            let operator = operation.sql_operator();
            ("BIGINT", format!("{left} {operator} {right}"))
        }
        Error::UnsignedOverflow {
            operation,
            left,
            right,
        } => {
            let operator = operation.sql_operator();
            ("BIGINT UNSIGNED", format!("{left} {operator} {right}"))
        }
        Error::SignedSubtractOverflow { left, right } => ("BIGINT", format!("{left} - {right}")),
        Error::MixedIntegerOverflow {
            operation,
            signed,
            unsigned,
            signed_left,
        } => {
            let operator = operation.sql_operator();
            let expression = if signed_left {
                format!("{signed} {operator} {unsigned}")
            } else {
                format!("{unsigned} {operator} {signed}")
            };
            ("BIGINT UNSIGNED", expression)
        }
        Error::FloatingOverflow {
            operation,
            single_precision,
            left_bits,
            right_bits,
        } => {
            let float_type_name = match (single_precision, operation) {
                (false, _) => "DOUBLE",
                (true, FloatingOperation::Div) => "BINARY_FLOAT",
                (true, _) => "FLOAT",
            };
            let left = scientific_operand(f64::from_bits(left_bits));
            let right = scientific_operand(f64::from_bits(right_bits));
            (
                float_type_name,
                format!("{left} {} {right}", operation.sql_operator()),
            )
        }
        _ => return None,
    };
    Some((type_name, format!("'({operands})'")))
}
