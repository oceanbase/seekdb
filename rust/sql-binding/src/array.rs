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

use sql_parser::Node;
use sql_types::{
    IntegerType::{Signed, Unsigned},
    IntegerWidth::{Bits8, Bits32, Bits64},
};

use crate::Expression;
use crate::types::{ArrayElement, BINARY_COLLATION, ColumnType, ScalarType};

const COLLECTION_COLLATION: u16 = 46;
const MAX_COLLECTION_LENGTH: i32 = 536_870_911;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrayFunction {
    Construct,
    Length,
    Cardinality,
    Sum,
    Average,
    Min,
    Max,
    Contains,
    Membership,
    ElementAt,
    Position,
    ToString,
    Concat,
    Distinct,
    Compact,
    Sort,
    Slice,
    Append,
    Prepend,
    Remove,
    Overlaps,
    ContainsAll,
    Difference,
    Range,
    Union,
    Intersect,
    Except,
}

impl ArrayFunction {
    pub(crate) fn read(node: &Node) -> Option<(Self, &[Node])> {
        if let Some(elements) = node.array_literal_elements() {
            return Some((Self::Construct, elements));
        }
        if let Some(operands) = node.array_membership_operands() {
            return Some((Self::Membership, operands));
        }
        let (name, arguments) = node.unqualified_function()?;
        use ArrayFunction::*;
        [
            ("array_length", Length, 1, 1),
            ("cardinality", Cardinality, 1, 1),
            ("array_sum", Sum, 1, 1),
            ("array_avg", Average, 1, 1),
            ("array_min", Min, 1, 1),
            ("array_max", Max, 1, 1),
            ("array_contains", Contains, 2, 2),
            ("element_at", ElementAt, 2, 2),
            ("array_position", Position, 2, 2),
            ("array_to_string", ToString, 2, 3),
            ("array_concat", Concat, 1, usize::MAX),
            ("array_distinct", Distinct, 1, 1),
            ("array_compact", Compact, 1, 1),
            ("array_sort", Sort, 1, 1),
            ("array_slice", Slice, 2, 3),
            ("array_append", Append, 2, 2),
            ("array_prepend", Prepend, 2, 2),
            ("array_remove", Remove, 2, 2),
            ("array_overlaps", Overlaps, 2, 2),
            ("array_contains_all", ContainsAll, 2, 2),
            ("array_difference", Difference, 1, 1),
            ("array_range", Range, 1, 3),
            ("array_union", Union, 2, usize::MAX),
            ("array_intersect", Intersect, 2, usize::MAX),
            ("array_except", Except, 2, 2),
        ]
        .into_iter()
        .find_map(|(builtin, function, min, max)| {
            ((min..=max).contains(&arguments.len()) && name.eq_ignore_ascii_case(builtin))
                .then_some((function, arguments))
        })
    }
}

pub(crate) fn bind_array_call(function: ArrayFunction, operands: Vec<Expression>) -> Expression {
    let ty = result_type(function, &operands);
    Expression::ArrayCall {
        function,
        operands: operands.into_boxed_slice(),
        ty,
    }
}

fn result_type(function: ArrayFunction, operands: &[Expression]) -> Option<ColumnType> {
    use ArrayFunction::*;
    Some(match function {
        Construct => {
            let (element, depth) = constructor_type(operands)?;
            collection_type(element, depth, false)
        }
        Length | Cardinality => integer_type(Unsigned(Bits32), 10, 10),
        Sum => {
            let input = operands.first()?;
            match scalar_element(input) {
                Some(ArrayElement::Integer(Signed(_))) => integer_type(Signed(Bits64), 20, 20),
                Some(ArrayElement::Integer(Unsigned(_))) => integer_type(Unsigned(Bits64), 20, 20),
                Some(
                    ArrayElement::Float32
                    | ArrayElement::Float64
                    | ArrayElement::UnsignedFloat32
                    | ArrayElement::UnsignedFloat64,
                ) => double_type(),
                _ if is_null(input) => integer_type(Signed(Bits64), 20, 20),
                _ => return None,
            }
        }
        Average => double_type(),
        Min | Max => {
            let input = operands.first()?;
            if is_null(input) {
                integer_type(Unsigned(Bits8), 3, 3)
            } else {
                element_type(scalar_element(input)?)?
            }
        }
        Contains | Membership | ContainsAll | Overlaps => integer_type(Signed(Bits32), 20, 20),
        ElementAt => {
            let [input, index] = operands else {
                return None;
            };
            if is_null(index) {
                return None;
            }
            array_child_type(input)?
        }
        Position => integer_type(Signed(Bits64), 20, 20),
        Distinct | Compact | Sort | Slice => {
            let ty = operands.first()?.scalar_type()?;
            if !matches!(ty.scalar, ScalarType::Array { .. }) {
                return None;
            }
            ColumnType {
                nullable: true,
                ..ty
            }
        }
        // These functions derive their type from operand conversion or collection merging.
        ToString | Concat | Append | Prepend | Remove | Difference | Range | Union | Intersect
        | Except => return None,
    })
}

pub(crate) fn array_child_type(input: &Expression) -> Option<ColumnType> {
    Some(match input.scalar_type()?.scalar {
        ScalarType::Array {
            element: ArrayElement::Vector(dimensions),
            depth: 1,
        } => dense_vector_type(dimensions, true),
        ScalarType::Array { element, depth } if depth > 1 => {
            collection_type(element, depth - 1, true)
        }
        _ => element_type(scalar_element(input)?)?,
    })
}

pub(crate) fn aggregate_type(argument: &Expression) -> Option<ColumnType> {
    use ArrayElement as Element;
    let (element, depth) = if is_null(argument) {
        (Element::Integer(Unsigned(Bits8)), 1)
    } else {
        let ty = argument.scalar_type()?;
        match ty.scalar {
            ScalarType::Integer(integer) => (Element::Integer(integer), 1),
            ScalarType::Float32 => (Element::Float32, 1),
            ScalarType::Float64 => (Element::Float64, 1),
            ScalarType::UnsignedFloat32 => (Element::UnsignedFloat32, 1),
            ScalarType::UnsignedFloat64 => (Element::UnsignedFloat64, 1),
            ScalarType::Varchar if ty.collation != BINARY_COLLATION => (
                Element::Varchar(u32::try_from(ty.length).unwrap_or(262_144)),
                1,
            ),
            ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal => {
                let element = if ty.scale == 0 {
                    Element::Integer(Signed(Bits64))
                } else {
                    Element::Float64
                };
                (element, 1)
            }
            ScalarType::DenseVector(dimensions) => (Element::Vector(dimensions), 1),
            ScalarType::Array { element, depth } => (element, depth.checked_add(1)?),
            _ => return None,
        }
    };
    Some(collection_type(element, depth, true))
}

fn scalar_element(operand: &Expression) -> Option<ArrayElement> {
    match operand.scalar_type()?.scalar {
        ScalarType::Array { element, depth: 1 } => Some(element),
        ScalarType::DenseVector(_) => Some(ArrayElement::Float32),
        _ => None,
    }
}

pub(crate) fn constructor_type<'a>(operands: impl IntoIterator<Item = &'a Expression>) -> Option<(ArrayElement, u8)> {
    let mut element_type = None;
    for operand in operands {
        if is_null(operand) {
            continue;
        }
        let ty = operand.scalar_type()?;
        let input = match ty.scalar {
            ScalarType::Integer(Signed(Bits64)) => (ArrayElement::Integer(Signed(Bits64)), 1),
            ScalarType::Float32 => (ArrayElement::Float32, 1),
            ScalarType::Float64 => (ArrayElement::Float64, 1),
            ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal => {
                if ty.scale == 0 {
                    (ArrayElement::Integer(Signed(Bits64)), 1)
                } else {
                    (ArrayElement::Float64, 1)
                }
            }
            ScalarType::Character | ScalarType::Varchar if ty.collation != BINARY_COLLATION => {
                (ArrayElement::Varchar(262_144), 1)
            }
            ScalarType::DenseVector(dimensions) => (ArrayElement::Vector(dimensions), 1),
            ScalarType::Array { element, depth } => (element, depth.checked_add(1)?),
            _ => return None,
        };
        if element_type.is_some_and(|previous| previous != input) {
            return None;
        }
        element_type = Some(input);
    }
    Some(element_type.unwrap_or((ArrayElement::Integer(Unsigned(Bits8)), 1)))
}

fn is_null(expression: &Expression) -> bool {
    // An untyped output column can also represent an expression awaiting materialization.
    matches!(
        expression,
        Expression::Null
            | Expression::Parameter(crate::BoundParameter::Value {
                ty: crate::ParameterType::Null,
                ..
            })
    )
}

pub(crate) fn collection_type(element: ArrayElement, depth: u8, nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Array { element, depth },
        nullable,
        precision: 0,
        scale: 0,
        length: MAX_COLLECTION_LENGTH,
        length_in_characters: false,
        collation: COLLECTION_COLLATION,
    }
}

pub(crate) fn dense_vector_type(dimensions: u16, nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::DenseVector(dimensions),
        ..collection_type(ArrayElement::Vector(dimensions), 1, nullable)
    }
}

fn element_type(element: ArrayElement) -> Option<ColumnType> {
    Some(match element {
        ArrayElement::Integer(integer) => {
            let precision = crate::types::integer_display_precision(integer);
            integer_type(integer, precision, i32::from(precision))
        }
        ArrayElement::Float32 => ColumnType {
            scalar: ScalarType::Float32,
            ..double_type()
        },
        ArrayElement::Float64 => double_type(),
        ArrayElement::UnsignedFloat32 => ColumnType {
            scalar: ScalarType::UnsignedFloat32,
            ..double_type()
        },
        ArrayElement::UnsignedFloat64 => ColumnType {
            scalar: ScalarType::UnsignedFloat64,
            ..double_type()
        },
        ArrayElement::Varchar(_) | ArrayElement::Vector(_) => return None,
    })
}

fn integer_type(integer: sql_types::IntegerType, precision: i16, length: i32) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Integer(integer),
        nullable: true,
        precision,
        scale: 0,
        length,
        length_in_characters: false,
        collation: BINARY_COLLATION,
    }
}

fn double_type() -> ColumnType {
    ColumnType {
        scalar: ScalarType::Float64,
        nullable: true,
        precision: -1,
        scale: -1,
        length: -1,
        length_in_characters: false,
        collation: BINARY_COLLATION,
    }
}
