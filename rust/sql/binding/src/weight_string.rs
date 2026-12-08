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

use sql_parser::{Node, NodeKind, expression::StringEditFunction};

use crate::{
    ColumnType, Expression, QueryContext,
    scalar::{encoding_input_width, same_utf8mb4_charset},
    types::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI},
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

    pub(crate) fn bind(self, input: Expression, context: Option<QueryContext<'_>>) -> Option<Expression> {
        if input.value_width() != 1 {
            return None;
        }
        let ty = if let Some(context) = context {
            Some(self.result_type(&input, context.connection_collation)?)
        } else {
            None
        };
        let operands = [self.result_length, self.weights, self.flags, self.binary];
        let mut values = Vec::with_capacity(1 + operands.len());
        values.push(input);
        for value in operands {
            let value = i64::try_from(value).ok()?;
            values.push(Expression::SignedInteger { value, length: 0, precision: 0 });
        }
        Some(Expression::StringEdit {
            function: StringEditFunction::WeightString,
            name: b"weight_string".as_slice().into(),
            operands: values.into_boxed_slice(),
            ty,
        })
    }

    fn result_type(self, input: &Expression, connection_collation: u16) -> Option<ColumnType> {
        let source = input.scalar_type();
        let length = if let Some(length) = source.and_then(temporal_width) {
            length
        } else if self.result_length != 0 {
            self.result_length
        } else if self.binary != 0 {
            self.weights
        } else {
            let collation = source.map_or(BINARY_COLLATION, |ty| ty.collation);
            let bytes: u64 = if collation == BINARY_COLLATION {
                1
            } else if same_utf8mb4_charset(collation, UTF8MB4_GENERAL_CI) {
                4
            } else {
                return None;
            };
            let width = u64::try_from(encoding_input_width(input, connection_collation)?).ok()?;
            bytes.checked_mul(self.weights.max(width.checked_mul(bytes)?))?
        };
        Some(ColumnType {
            scalar: ScalarType::Varchar,
            nullable: true,
            precision: -1,
            scale: -1,
            length: i32::try_from(length).ok()?,
            length_in_characters: false,
            collation: BINARY_COLLATION,
        })
    }
}

fn temporal_width(ty: ColumnType) -> Option<u64> {
    let base = match ty.scalar {
        ScalarType::Date | ScalarType::MysqlDate => return Some(10),
        ScalarType::DateTime | ScalarType::MysqlDateTime | ScalarType::Timestamp => 19,
        ScalarType::Time => 10,
        _ => return None,
    };
    let scale = u64::try_from(ty.scale.max(0)).ok()?;
    Some(base + if scale == 0 { 0 } else { scale + 1 })
}
