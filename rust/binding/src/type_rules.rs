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

use query::{
    Assignment, AssignmentValue, BoundParameter, ComparisonType, Expr, ExprType,
    ColumnRef, same_comparison_type,
};
use sql_types::{
    postgres::{Builtin, TypeRef}, CollationCoercibility, SqlCollation, SqlType, TextCollation,
    column::{ColumnType, ScalarType, BINARY_COLLATION},
};

pub(crate) fn bind_comparison(
    left: &mut Expr,
    right: &mut Expr,
) -> Option<ComparisonType> {
    if !comparable_expressions(left, right) {
        return None;
    }
    let (left_type, right_type) = (comparison_input_type(left), comparison_input_type(right));
    constrain_parameter(left, right_type);
    constrain_parameter(right, left_type);
    Some(comparison_type(left, right))
}

pub(crate) fn explicit_collation<'a>(
    values: impl IntoIterator<Item = &'a Expr>,
) -> error::Result<Option<sql_types::TextCollation>> {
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
                return Err(crate::diagnostic::collation());
            }
        }
        chosen = Some(collation);
    }
    Ok(chosen)
}

pub(crate) fn bind_membership_item(subject: &Expr, value: &mut Expr) -> bool {
    if !comparable_membership_operands(subject, value) {
        return false;
    }
    constrain_parameter(value, comparison_input_type(subject));
    true
}

pub(crate) fn bind_membership_subject(subject: &mut Expr, values: &[Expr]) {
    constrain_parameter(subject, common_input_type(values));
}

pub(crate) fn bind_range(
    subject: &mut Expr,
    lower: &mut Expr,
    upper: &mut Expr,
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

fn common_input_type<'a>(inputs: impl IntoIterator<Item = &'a Expr>) -> Option<(SqlType, TypeRef)> {
    let mut types = inputs
        .into_iter()
        .filter(|input| !matches!(input, Expr::Null))
        .map(comparison_input_type);
    let first = types.next().flatten()?;
    types.all(|ty| ty == Some(first)).then_some(first)
}

fn constrain_parameter(expression: &mut Expr, ty: Option<(SqlType, TypeRef)>) {
    if let Expr::Parameter(BoundParameter::Prepare { expected, logical_type, .. }) = expression {
        if let Some((value, inferred)) = ty {
            *expected = Some(value);
            logical_type.get_or_insert(inferred);
        }
    }
}

fn comparison_input_type(expression: &Expr) -> Option<(SqlType, TypeRef)> {
    let ExprType::Resolved { ty, .. } = expression.result_type() else { return None };
    // An untyped parameter takes the operator argument type, without
    // the column's length modifier. varchar uses the text operators.
    let operand = crate::comparison::operand_type(expression.logical_type()?.builtin()?);
    Some((ty, operand.type_ref()))
}

/// DDL conversions follow the same assignment cast rules as row writes.
pub fn assignment_expression(
    catalog: &dyn crate::catalog::Builtins,
    value: Expr,
    target: TypeRef,
) -> error::Result<Expr> {
    crate::overload::coerce(catalog, value, TypeRef { typmod: -1, ..target },
        sql_types::postgres::routines::Coercion::Assignment)
}

pub(crate) fn bind_assignment(
    catalog: &impl crate::catalog::CatalogSnapshot,
    column: crate::CatalogColumnId,
    declared_type: ColumnType,
    logical_type: Option<TypeRef>,
    mut value: AssignmentValue,
) -> error::Result<Option<Assignment>> {
    let Some(target_type) = declared_type.sql_type(CollationCoercibility::Implicit) else {
        return Ok(None);
    };
    if let AssignmentValue::Scalar(expression) = &mut value {
        if let (Some(catalog), Some(ty)) = (catalog.builtins(), logical_type) {
            // The storage assignment enforces the length without the truncation
            // that PostgreSQL permits for an explicit varchar(n) cast.
            // Row literals are checked against pg_attribute by the destination
            // relation. Keep the input as text until the descriptor is known.
            let ty = if ty.builtin().is_some() {
                ty
            } else {
                Builtin::Text.type_ref()
            };
            let input = std::mem::replace(expression, Expr::Null);
            *expression = assignment_expression(catalog, input, ty)?;
        } else {
            constrain_parameter(expression, logical_type.map(|ty| (target_type, TypeRef { typmod: -1, ..ty })));
        }
    }
    Ok(Some(Assignment { column, target_type, value }))
}

pub(crate) fn bind_projection_parameter(expression: &mut Expr) {
    if let Expr::Parameter(BoundParameter::Prepare { expected, logical_type, .. }) = expression {
        let ty = logical_type.get_or_insert(Builtin::Text.type_ref());
        *expected = ty.builtin().map(Builtin::value_type);
    }
}

pub(crate) fn bind_integer_parameter(expression: &mut Expr) {
    let ty = SqlType::Integer(sql_types::IntegerType::Signed(sql_types::IntegerWidth::Bits64));
    constrain_parameter(expression, Some((ty, Builtin::Int8.type_ref())));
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

pub(crate) fn bind_string_parameter(expression: &mut Expr, collation: u16) {
    let expected = string_parameter_type(collation).sql_type(CollationCoercibility::Coercible);
    constrain_parameter(expression, expected.map(|ty| (ty, Builtin::Text.type_ref())));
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

fn expression_text_collation(operand: &Expr) -> Option<(u16, Option<u8>)> {
    let ty = match operand.result_type() {
        ExprType::Resolved { ty, .. }
        | ExprType::Parameter { expected: Some(ty) } => ty,
        _ => return None,
    };
    match ty {
        SqlType::Varchar(ty) | SqlType::Char(ty) => match ty.text.collation {
            SqlCollation::Supported(collation) => Some((collation.catalog_id(), Some(ty.text.coercibility as u8))),
            SqlCollation::Other(_) => None,
        },
        _ => None,
    }
}

pub(crate) fn common_text_collation<'a>(
    operands: impl IntoIterator<Item = &'a Expr>,
) -> Option<sql_types::TextCollation> {
    let mut text = operands.into_iter().filter(|operand| !crate::set::is_null_output(operand));
    let first = expression_text_collation(text.next()?)?;
    let (id, _) = text.try_fold(first, |current, operand| {
        merge_string_collation(current, expression_text_collation(operand)?)
    })?;
    sql_types::TextCollation::from_catalog_id(id)
}

/// PostgreSQL casts and table columns may have different physical text
/// metadata. The SQL collation belongs to the comparison operation.
pub(crate) fn postgres_text_comparison(value: &Expr) -> Option<ComparisonType> {
    value.logical_type()?.builtin().filter(|ty| ty.category() == "S")
        .map(|_| ComparisonType::Text(sql_types::TextCollation::Utf8mb4Bin))
}

pub(crate) fn postgres_comparison_type(left: &Expr, right: &Expr) -> ComparisonType {
    postgres_text_comparison(left).and(postgres_text_comparison(right))
        .unwrap_or_else(|| comparison_type(left, right))
}

pub(crate) fn comparison_type(left: &Expr, right: &Expr) -> ComparisonType {
    common_text_collation([left, right]).map_or(ComparisonType::Value, ComparisonType::Text)
}

pub(crate) fn membership_comparison_type(
    subject: &Expr,
    values: &[Expr],
) -> ComparisonType {
    let mut comparisons = values
        .iter()
        .filter(|value| !matches!(value, Expr::Null))
        .map(|value| comparison_type(subject, value));
    let first = comparisons.next().unwrap_or_default();
    if comparisons.all(|comparison| comparison == first) {
        first
    } else {
        ComparisonType::Value
    }
}

fn comparable_membership_operands(left: &Expr, right: &Expr) -> bool {
    match (left, right) {
        (Expr::Row(left), Expr::Row(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| comparable_expressions(left, right))
        }
        (Expr::Row(_), _) | (_, Expr::Row(_)) => false,
        _ => comparable_expressions(left, right),
    }
}

pub(crate) fn comparable_columns(left: ColumnRef, right: ColumnRef) -> bool {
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

fn comparable_expressions(left: &Expr, right: &Expr) -> bool {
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
