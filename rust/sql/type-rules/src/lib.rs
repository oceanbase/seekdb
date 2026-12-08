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

//! SQL type rules shared by query binding and schema expressions.

mod floating_declaration;
mod integer_declaration;
mod string_declaration;
mod temporal;

pub use temporal::{bind_temporal_declaration, temporal_cast, TemporalDeclarationError};
pub use floating_declaration::{floating_declaration, FloatingDeclaration};
pub use integer_declaration::{bind_bit_declaration, bind_integer_declaration, declared_integer_type, IntegerDeclaration, INTEGER_DISPLAY_WIDTH_LIMIT};
pub use string_declaration::{bind_string_declaration, string_declaration_width, StringDeclaration};

use parser::{Node, NodeKind, TypeName, TypeSyntax, expression::{integer_literal_value, type_syntax}};
use sql_types::cast::{CastTarget, StringCastKind, TemporalCastKind};

pub struct CastSyntax<'a> {
    pub value: &'a Node,
    pub target: CastTarget,
    pub charset: &'a [u8],
}

pub fn scalar_cast(node: &Node) -> Option<CastSyntax<'_>> {
    let (value, syntax) = node.cast_parts()?;
    let (target, charset) = scalar_cast_syntax(syntax)?;
    Some(CastSyntax { value, target, charset })
}

pub fn scalar_cast_type(target: &Node) -> Option<(CastTarget, &[u8])> {
    (target.kind() == NodeKind::CastType).then(|| type_syntax(target)).and_then(scalar_cast_syntax)
}

fn scalar_cast_syntax(syntax: TypeSyntax<'_>) -> Option<(CastTarget, &[u8])> {
    use sql_types::{DecimalType, IntegerType, IntegerWidth::Bits64};

    if matches!(syntax.name, TypeName::Char | TypeName::Binary | TypeName::VarBinary) {
        let length = match syntax.parameters {
            [] => None,
            [parameter] if matches!(parameter.kind(), NodeKind::Int | NodeKind::Uint | NodeKind::HiddenInt) => {
                Some(u32::try_from(integer_literal_value(parameter)).ok()?)
            }
            [parameter] if parameter.kind() == NodeKind::Number => {
                let whole = std::str::from_utf8(parameter.as_text()).ok()?.split_once('.')?.0;
                Some(if whole.is_empty() { 0 } else { whole.parse::<u32>().ok()? })
            }
            _ => return None,
        };
        // The descriptor uses -1 for an omitted length or one beyond its signed range.
        let length = length.and_then(|length| i32::try_from(length).ok()).unwrap_or(-1);
        let kind = match syntax.name {
            TypeName::Char => StringCastKind::Char,
            TypeName::Binary => StringCastKind::Binary,
            _ => StringCastKind::BinaryOperator,
        };
        return Some((CastTarget::String { length, kind }, syntax.charset));
    }
    if syntax.parameters.iter().any(|parameter| !matches!(parameter.kind(), NodeKind::Int | NodeKind::Uint)) {
        return None;
    }
    let temporal = |kind, scale: u64| CastTarget::Temporal { kind, scale: scale.min(i16::MAX as u64) as i16 };
    let target = match syntax.name {
        TypeName::Signed => CastTarget::Integer(IntegerType::Signed(Bits64)),
        TypeName::Unsigned => CastTarget::Integer(IntegerType::Unsigned(Bits64)),
        TypeName::Decimal => {
            let precision = if syntax.has_precision { syntax.precision } else { 10 };
            let scale = if syntax.has_scale { syntax.scale } else { 0 };
            if precision == 0 && scale != 0 {
                return None;
            }
            let zero_precision = precision == 0;
            let precision = if zero_precision { 10 } else { precision };
            let ty = DecimalType::new(precision.try_into().ok()?, scale.try_into().ok()?).ok()?;
            CastTarget::Decimal { ty, zero_precision }
        }
        TypeName::Float if syntax.precision <= u64::from(f64::MANTISSA_DIGITS) => {
            CastTarget::Float { precision: syntax.precision as u8 }
        }
        TypeName::Double => CastTarget::Double,
        TypeName::Json => CastTarget::Json,
        TypeName::Date => temporal(TemporalCastKind::Date, syntax.length),
        TypeName::DateTime if syntax.scale <= 6 => temporal(TemporalCastKind::DateTime, syntax.scale),
        TypeName::Time if syntax.scale <= 6 => temporal(TemporalCastKind::Time, syntax.scale),
        TypeName::Year => temporal(TemporalCastKind::Year, syntax.length),
        _ => return None,
    };
    Some((target, &[]))
}
