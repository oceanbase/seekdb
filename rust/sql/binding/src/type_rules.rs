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

use bound_statement::{
    Assignment, AssignmentValue, BoundParameter, ComparisonType, BoundExpr, BoundExprType,
    BoundColumnRef, same_comparison_type,
};
use sql_types::{
    BinaryStringType, CollationCoercibility, SqlCollation, SqlType, TextCollation,
    column::{ColumnType, ScalarType, BINARY_COLLATION},
};

pub(crate) fn bind_comparison(
    left: &mut BoundExpr,
    right: &mut BoundExpr,
) -> Option<ComparisonType> {
    if !comparable_expressions(left, right) {
        return None;
    }
    let (left_type, right_type) = (comparison_input_type(left), comparison_input_type(right));
    constrain_parameter(left, right_type);
    constrain_parameter(right, left_type);
    Some(comparison_type(left, right))
}

pub(crate) fn explicit_collation<'a, E>(
    values: impl IntoIterator<Item = &'a BoundExpr>,
) -> Result<Option<sql_types::TextCollation>, crate::BindError<E>> {
    let mut chosen = None;
    for value in values {
        if value.collation_coercibility() != CollationCoercibility::Explicit {
            continue;
        }
        let Some(collation) = value.scalar_type()
            .and_then(|ty| sql_types::TextCollation::from_catalog_id(ty.collation))
        else {
            continue;
        };
        if let Some(previous) = chosen {
            if previous != collation {
                return Err(crate::BindError::CollationConflict(previous, collation));
            }
        }
        chosen = Some(collation);
    }
    Ok(chosen)
}

pub(crate) fn bind_membership_item(subject: &BoundExpr, value: &mut BoundExpr) -> bool {
    if !comparable_membership_operands(subject, value) {
        return false;
    }
    constrain_parameter(value, comparison_input_type(subject));
    true
}

pub(crate) fn bind_membership_subject(subject: &mut BoundExpr, values: &[BoundExpr]) {
    constrain_parameter(subject, common_input_type(values));
}

pub(crate) fn bind_range(
    subject: &mut BoundExpr,
    lower: &mut BoundExpr,
    upper: &mut BoundExpr,
) -> Option<[ComparisonType; 2]> {
    if !comparable_expressions(subject, lower) || !comparable_expressions(subject, upper) {
        return None;
    }
    let subject_type = comparison_input_type(subject);
    constrain_parameter(subject, common_input_type([&*lower, &*upper]));
    constrain_parameter(lower, subject_type);
    constrain_parameter(upper, subject_type);
    Some([
        comparison_type(subject, lower),
        comparison_type(subject, upper),
    ])
}

fn common_input_type<'a>(inputs: impl IntoIterator<Item = &'a BoundExpr>) -> Option<SqlType> {
    let mut types = inputs
        .into_iter()
        .filter(|input| !matches!(input, BoundExpr::Null))
        .map(comparison_input_type);
    let first = types.next().flatten()?;
    types.all(|ty| ty == Some(first)).then_some(first)
}

fn constrain_parameter(expression: &mut BoundExpr, ty: Option<SqlType>) {
    if let BoundExpr::Parameter(BoundParameter::Prepare { expected, .. }) = expression {
        *expected = ty;
    }
}

fn comparison_input_type(expression: &BoundExpr) -> Option<SqlType> {
    match expression.result_type() {
        BoundExprType::Resolved { ty, .. } if ty != SqlType::Null => Some(ty),
        _ => None,
    }
}

pub(crate) fn bind_assignment(
    column: crate::CatalogColumnId,
    declared_type: ColumnType,
    mut value: AssignmentValue,
) -> Option<Assignment> {
    let target_type = declared_type.sql_type(CollationCoercibility::Implicit)?;
    if let AssignmentValue::Scalar(expression) = &mut value {
        constrain_parameter(expression, Some(target_type));
    }
    Some(Assignment {
        column,
        target_type,
        value,
    })
}

pub(crate) fn bind_projection_parameter(expression: &mut BoundExpr) {
    constrain_parameter(
        expression,
        Some(SqlType::Varbinary(BinaryStringType {
            max_bytes: BinaryStringType::MAX_VARBINARY_BYTES,
            coercibility: CollationCoercibility::Coercible,
        })),
    );
}

pub(crate) fn bind_integer_parameter(expression: &mut BoundExpr) {
    constrain_parameter(expression, Some(SqlType::Integer(sql_types::IntegerType::Signed(
        sql_types::IntegerWidth::Bits64,
    ))));
}

pub(crate) fn string_parameter_type(collation: u16) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Varchar,
        nullable: true,
        precision: -1,
        scale: -1,
        length: i32::from(u16::MAX),
        length_in_characters: true,
        collation,
    }
}

pub(crate) fn bind_string_parameter(expression: &mut BoundExpr, collation: u16) {
    let expected = string_parameter_type(collation).sql_type(CollationCoercibility::Coercible);
    constrain_parameter(expression, expected);
}

pub(crate) fn merge_string_collation(
    left: (u16, Option<u8>), right: (u16, Option<u8>),
) -> Option<(u16, Option<u8>)> {
    const UTF8MB4_BIN_COLLATION: u16 = TextCollation::Utf8mb4Bin.catalog_id();
    let (left_id, left_rank) = left;
    let (right_id, right_rank) = right;
    if left_id == right_id {
        return Some((left_id, left_rank.zip(right_rank).map(|(left, right)| left.min(right))));
    }
    let binary = left_id == BINARY_COLLATION || right_id == BINARY_COLLATION;
    if !binary && !crate::scalar::same_utf8mb4_charset(left_id, right_id) {
        return None;
    }
    let (left_rank, right_rank) = (left_rank?, right_rank?);
    match left_rank.cmp(&right_rank) {
        std::cmp::Ordering::Less => Some(left),
        std::cmp::Ordering::Greater => Some(right),
        std::cmp::Ordering::Equal if left_rank == CollationCoercibility::Explicit as u8 => None,
        std::cmp::Ordering::Equal if matches!(left_id, BINARY_COLLATION | UTF8MB4_BIN_COLLATION) => Some(left),
        std::cmp::Ordering::Equal if matches!(right_id, BINARY_COLLATION | UTF8MB4_BIN_COLLATION) => Some(right),
        std::cmp::Ordering::Equal => None,
    }
}

fn expression_text_collation(operand: &BoundExpr) -> Option<(u16, Option<u8>)> {
    let ty = match operand.result_type() {
        BoundExprType::Resolved { ty, .. }
        | BoundExprType::Parameter { expected: Some(ty) } => ty,
        _ => return None,
    };
    let text = match ty {
        SqlType::Varchar(ty) | SqlType::Char(ty) => ty.text,
        SqlType::Text(ty) => ty.text,
        _ => return None,
    };
    match text.collation {
        SqlCollation::Supported(collation) => Some((collation.catalog_id(), Some(text.coercibility as u8))),
        SqlCollation::Other(_) => None,
    }
}

pub(crate) fn common_text_collation<'a>(
    operands: impl IntoIterator<Item = &'a BoundExpr>,
) -> Option<sql_types::TextCollation> {
    let mut text = operands.into_iter().filter(|operand| !crate::set::is_null_output(operand));
    let first = expression_text_collation(text.next()?)?;
    let (id, _) = text.try_fold(first, |current, operand| {
        merge_string_collation(current, expression_text_collation(operand)?)
    })?;
    sql_types::TextCollation::from_catalog_id(id)
}

pub(crate) fn comparison_type(left: &BoundExpr, right: &BoundExpr) -> ComparisonType {
    common_text_collation([left, right]).map_or(ComparisonType::Value, ComparisonType::Text)
}

pub(crate) fn membership_comparison_type(
    subject: &BoundExpr,
    values: &[BoundExpr],
) -> ComparisonType {
    let mut comparisons = values
        .iter()
        .filter(|value| !matches!(value, BoundExpr::Null))
        .map(|value| comparison_type(subject, value));
    let first = comparisons.next().unwrap_or_default();
    if comparisons.all(|comparison| comparison == first) {
        first
    } else {
        ComparisonType::Value
    }
}

fn comparable_membership_operands(left: &BoundExpr, right: &BoundExpr) -> bool {
    match (left, right) {
        (BoundExpr::Row(left), BoundExpr::Row(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| comparable_expressions(left, right))
        }
        (BoundExpr::Row(_), _) | (_, BoundExpr::Row(_)) => false,
        _ => comparable_expressions(left, right),
    }
}

pub(crate) fn comparable_columns(left: BoundColumnRef, right: BoundColumnRef) -> bool {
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

fn comparable_expressions(left: &BoundExpr, right: &BoundExpr) -> bool {
    let compatible_text = common_text_collation([left, right]).is_some();
    let (Some(left), Some(right)) = (left.scalar_type(), right.scalar_type()) else {
        return true;
    };
    same_comparison_type(left, right)
        || enum_set_comparison(left.scalar, right.scalar)
        || compatible_text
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
