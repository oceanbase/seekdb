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

use parser::{Node, NodeKind, expression::StringEditFunction};

use crate::{
    BoundExpr, BindingContext,
    scalar::encoding_input_width,
    types::LogicalTypeId,
};

// The weight transform consumes these flag bits in the character set runtime.
const MAX_LEVEL: u64 = 6;
const PAD_WITH_SPACE: u64 = 0x40;
const DESCENDING: u64 = 0x100;
const REVERSE: u64 = 0x10000;

#[derive(Clone, Copy)]
pub(crate) struct WeightString {
    pub result_length: u64,
    pub weights: u64,
    pub flags: u64,
    pub binary: u64,
}

pub(crate) enum WeightOptionError {
    IntegerRequired,
    ZeroLength,
    BinaryLevels,
}

fn integer(node: &Node) -> Result<u64, WeightOptionError> {
    if !matches!(node.kind(), NodeKind::Int | NodeKind::Uint) {
        return Err(WeightOptionError::IntegerRequired);
    }
    node.literal().map(|value| value.integer).ok_or(WeightOptionError::IntegerRequired)
}

fn level_index(node: &Node) -> Result<u64, WeightOptionError> {
    Ok(integer(node)?.clamp(1, MAX_LEVEL) - 1)
}

pub(crate) fn options(node: &Node) -> Result<WeightString, WeightOptionError> {
    let syntax = node.weight_string_options();
    let (weights, mut flags) = if let Some(length) = syntax.length.first() {
        let weights = integer(length)?;
        if weights == 0 {
            return Err(WeightOptionError::ZeroLength);
        }
        (weights, PAD_WITH_SPACE)
    } else {
        (0, 0)
    };
    if syntax.binary && !syntax.levels.is_empty() {
        return Err(WeightOptionError::BinaryLevels);
    }
    for level in syntax.levels {
        let level = level.weight_level();
        let (first, last) = match level.numbers {
            [first] => {
                let first = level_index(first)?;
                (first, first)
            }
            [first, last] => {
                let first = level_index(first)?;
                (first, first.max(level_index(last)?))
            }
            _ => return Err(WeightOptionError::IntegerRequired),
        };
        let mut bits = 1;
        if level.descending { bits |= DESCENDING; }
        if level.reverse { bits |= REVERSE; }
        for index in first..=last {
            flags |= bits << index;
        }
    }
    Ok(WeightString { result_length: 0, weights, flags, binary: u64::from(syntax.binary) })
}

impl WeightString {
    pub(crate) fn read(node: &Node) -> Option<(&Node, Self)> {
        let (name, arguments) = node.unqualified_function()?;
        if !name.eq_ignore_ascii_case("weight_string") {
            return None;
        }
        match arguments {
            [value] => Some((value, options(node).ok()?)),
            // Stored view definitions print the already expanded argument list.
            [value, length, weights, flags, binary] => Some((value, Self {
                result_length: integer(length).ok()?,
                weights: integer(weights).ok()?,
                flags: integer(flags).ok()?,
                binary: integer(binary).ok()?,
            })),
            _ => None,
        }
    }

    pub(crate) fn bind(self, input: BoundExpr, context: Option<BindingContext<'_>>) -> Option<BoundExpr> {
        if input.value_width() != 1 {
            return None;
        }
        let return_type = if let Some(context) = context {
            Some(self.result_type(&input, context.connection_collation)?)
        } else {
            None
        };
        let operands = [self.result_length, self.weights, self.flags, self.binary];
        let mut values = Vec::with_capacity(1 + operands.len());
        values.push(input);
        for value in operands {
            let value = i64::try_from(value).ok()?;
            values.push(BoundExpr::SignedInteger { value, length: 0, precision: 0 });
        }
        Some(BoundExpr::StringEdit {
            function: StringEditFunction::WeightString,
            name: b"weight_string".as_slice().into(),
            operands: values.into_boxed_slice(),
            nullable: true,
            length: -1,
            return_type,
        })
    }

    fn result_type(
        self,
        input: &BoundExpr,
        connection_collation: charset::TextCollation,
    ) -> Option<::types::LogicalType> {
        let source = input.operand_type();
        let length = if let Some(length) = source.and_then(temporal_width) {
            length
        } else if self.result_length != 0 {
            self.result_length
        } else if self.binary != 0 {
            self.weights
        } else {
            let bytes = u64::from(crate::scalar::encoding_unit_width(input)?);
            let width = u64::try_from(encoding_input_width(input, connection_collation)?).ok()?;
            bytes.checked_mul(self.weights.max(width.checked_mul(bytes)?))?
        };
        crate::types::string(
            LogicalTypeId::Varbinary,
            i32::try_from(length).ok()?,
            None,
        )
    }
}

fn temporal_width(column_type: &::types::LogicalType) -> Option<u64> {
    let base = match column_type.id() {
        LogicalTypeId::Date => return Some(10),
        LogicalTypeId::DateTime | LogicalTypeId::Timestamp => 19,
        LogicalTypeId::Time => 10,
        _ => return None,
    };
    let scale = u64::try_from(column_type.scale().max(0)).ok()?;
    Some(base + if scale == 0 { 0 } else { scale + 1 })
}

#[test]
fn explicit_weight_widths_override_the_default_and_reject_overflow() {
    use charset::TextCollation::C;
    let source = crate::scalar::text_literal(
        b"abcd".as_slice().into(), Some(C), crate::LiteralForm::Text,
    ).unwrap();
    let options = WeightString { result_length: 9, weights: 7, flags: 0, binary: 1 };
    let width = |opts: WeightString| opts.result_type(&source, C).and_then(|t| t.binary_width());
    assert_eq!(width(options), Some(9));
    assert_eq!(width(WeightString { result_length: 0, ..options }), Some(7));
    assert_eq!(width(WeightString { result_length: u64::MAX, ..options }), None);
    assert_eq!(width(WeightString { result_length: 0, weights: u64::MAX, binary: 0, ..options }), None);
}
