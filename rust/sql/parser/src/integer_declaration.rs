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

use crate::{Node, NodeKind, TypeName, TypeSyntax};
use sql_types::{BitType, IntegerType, IntegerWidth};

pub const INTEGER_DISPLAY_WIDTH_LIMIT: i16 = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegerDeclaration {
    pub ty: IntegerType,
    pub declared_display_width: Option<i16>,
}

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

pub(crate) fn saturating_decimal_prefix(text: &[u8]) -> u64 {
    text.iter().take_while(|&&byte| byte != b'.').fold(0u64, |value, &digit| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(digit - b'0'))
    })
}

/// Select the logical integer representation independently of display width.
pub fn declared_integer_type(syntax: &TypeSyntax<'_>) -> Option<IntegerType> {
    use IntegerWidth::*;
    let width = match syntax.name {
        TypeName::TinyInteger | TypeName::Boolean => Bits8,
        TypeName::SmallInteger => Bits16,
        TypeName::MediumInteger => Bits24,
        TypeName::Integer => Bits32,
        TypeName::BigInteger | TypeName::Signed | TypeName::Unsigned => Bits64,
        _ => return None,
    };
    Some(if syntax.is_unsigned || syntax.zerofill || syntax.name == TypeName::Unsigned {
        IntegerType::Unsigned(width)
    } else {
        IntegerType::Signed(width)
    })
}

/// Bind the integer type and validate explicit width syntax. Consumers supply
/// their own display defaults and retain any presentation attributes.
pub fn bind_integer_declaration<'a>(
    syntax: &TypeSyntax<'a>,
) -> Result<Option<IntegerDeclaration>, IntegerDeclarationError<'a>> {
    let Some(ty) = declared_integer_type(syntax) else {
        return Ok(None);
    };
    let mut length = syntax.length;
    for (index, parameter) in syntax.parameters.iter().enumerate() {
        if let Some(value) = type_parameter_integer_part(parameter)? {
            if index == 0 {
                length = value;
            }
        }
    }
    // The existing declaration ABI stores explicit display width as signed i16.
    let width = if syntax.name == TypeName::Boolean {
        1
    } else {
        length as i16
    };
    if width > INTEGER_DISPLAY_WIDTH_LIMIT {
        return Err(IntegerDeclarationError::DisplayWidthTooLarge);
    }
    Ok(Some(IntegerDeclaration {
        ty,
        declared_display_width: (width > 0).then_some(width),
    }))
}

/// Bind the width of a BIT declaration for both column and routine types.
pub fn bind_bit_declaration<'a>(
    syntax: &TypeSyntax<'a>,
) -> Result<BitType, IntegerDeclarationError<'a>> {
    let width = match syntax.parameters.first() {
        Some(parameter) => type_parameter_integer_part(parameter)?.unwrap_or(syntax.length),
        None => 1,
    };
    BitType::declare(width).ok_or(IntegerDeclarationError::DisplayWidthTooLarge)
}
