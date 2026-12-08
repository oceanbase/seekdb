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

//! Comparison admissibility and prepared parameter types.

use bound_statement::{BoundParameter, Expression, ValueRef, same_comparison_type};
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, column::ScalarType};

pub(crate) fn bind_comparison(left: &mut Expression, right: &mut Expression) -> bool {
    if !comparable_expressions(left, right) {
        return false;
    }
    let (left_type, right_type) = (comparison_input_type(left), comparison_input_type(right));
    constrain_parameter(left, right_type);
    constrain_parameter(right, left_type);
    true
}

pub(crate) fn bind_membership_item(subject: &Expression, value: &mut Expression) -> bool {
    if !comparable_membership_operands(subject, value) {
        return false;
    }
    constrain_parameter(value, comparison_input_type(subject));
    true
}

pub(crate) fn bind_membership_subject(subject: &mut Expression, values: &[Expression]) {
    constrain_parameter(subject, common_input_type(values));
}

pub(crate) fn bind_range(
    subject: &mut Expression,
    lower: &mut Expression,
    upper: &mut Expression,
) -> bool {
    if !comparable_expressions(subject, lower) || !comparable_expressions(subject, upper) {
        return false;
    }
    let subject_type = comparison_input_type(subject);
    constrain_parameter(subject, common_input_type([&*lower, &*upper]));
    constrain_parameter(lower, subject_type);
    constrain_parameter(upper, subject_type);
    true
}

fn common_input_type<'a>(inputs: impl IntoIterator<Item = &'a Expression>) -> Option<SqlType> {
    let mut types = inputs
        .into_iter()
        .filter(|input| !matches!(input, Expression::Null))
        .map(comparison_input_type);
    let first = types.next().flatten()?;
    types.all(|ty| ty == Some(first)).then_some(first)
}

fn constrain_parameter(expression: &mut Expression, ty: Option<SqlType>) {
    if let Expression::Parameter(BoundParameter::Prepare { expected, .. }) = expression {
        *expected = ty;
    }
}

fn comparison_input_type(expression: &Expression) -> Option<SqlType> {
    match expression {
        Expression::UnsignedInteger { .. } => Some(SqlType::Integer(IntegerType::Unsigned(
            IntegerWidth::Bits64,
        ))),
        Expression::Boolean(_) | Expression::Negate(_) | Expression::Predicate(_) => {
            Some(SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)))
        }
        _ => {
            let coercibility = if matches!(expression, Expression::Literal(_)) {
                CollationCoercibility::Coercible
            } else {
                CollationCoercibility::Implicit
            };
            expression.scalar_type()?.native_sql_type(coercibility)
        }
    }
}

fn comparable_membership_operands(left: &Expression, right: &Expression) -> bool {
    match (left, right) {
        (Expression::Row(left), Expression::Row(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| comparable_expressions(left, right))
        }
        (Expression::Row(_), _) | (_, Expression::Row(_)) => false,
        _ => comparable_expressions(left, right),
    }
}

pub(crate) fn comparable_columns(left: ValueRef, right: ValueRef) -> bool {
    let (left, right) = (left.ty(), right.ty());
    same_comparison_type(left, right) || enum_set_comparison(left.scalar, right.scalar)
}

fn enum_set_comparison(left: ScalarType, right: ScalarType) -> bool {
    // Explicit predicates use the operator's coercion of labels or numeric values.
    let comparable = |other: ScalarType| {
        other.is_enum_or_set()
            || other.is_numeric()
            || matches!(other, ScalarType::Character | ScalarType::Varchar)
    };
    (left.is_enum_or_set() && comparable(right)) || (right.is_enum_or_set() && comparable(left))
}

fn comparable_expressions(left: &Expression, right: &Expression) -> bool {
    let left_explicit = matches!(left, Expression::Collate { .. });
    let right_explicit = matches!(right, Expression::Collate { .. });
    let (Some(left), Some(right)) = (left.scalar_type(), right.scalar_type()) else {
        return true;
    };
    same_comparison_type(left, right)
        || enum_set_comparison(left.scalar, right.scalar)
        || (left_explicit != right_explicit
            && matches!(left.scalar, ScalarType::Varchar | ScalarType::Character)
            && matches!(right.scalar, ScalarType::Varchar | ScalarType::Character)
            && crate::scalar::same_utf8mb4_charset(left.collation, right.collation))
        || (left.scalar.is_numeric() && right.scalar.is_numeric())
        || (left.scalar == right.scalar
            && left.collation == right.collation
            && matches!(left.scalar, ScalarType::Varchar | ScalarType::Character))
        || (left.scalar == right.scalar
            && matches!(
                left.scalar,
                ScalarType::Time
                    | ScalarType::DateTime
                    | ScalarType::MysqlDateTime
                    | ScalarType::Timestamp
            ))
        || (left.collation == crate::types::BINARY_COLLATION
            && right.collation == crate::types::BINARY_COLLATION
            && matches!(
                (left.scalar, right.scalar),
                (
                    ScalarType::HexString,
                    ScalarType::Varchar | ScalarType::Character
                ) | (
                    ScalarType::Varchar | ScalarType::Character,
                    ScalarType::HexString
                )
            ))
}
