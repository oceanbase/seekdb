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

use crate::{Node, NodeKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerDeclarationError<'a> {
    InvalidParameter(&'a [u8]),
    DisplayWidthTooLarge,
}

/// Read the integer part of a numeric type parameter accepted by the grammar.
pub fn type_parameter_integer_part(
    parameter: &Node,
) -> Result<Option<u64>, IntegerDeclarationError<'_>> {
    if parameter.kind() != NodeKind::Number {
        return Ok(None);
    }
    let text = parameter.as_text();
    if !text.contains(&b'.') {
        return Err(IntegerDeclarationError::InvalidParameter(text));
    }
    Ok(Some(saturating_decimal_prefix(text)))
}

pub fn saturating_decimal_prefix(text: &[u8]) -> u64 {
    text.iter().take_while(|&&byte| byte != b'.').fold(0u64, |value, &digit| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'))
    })
}
