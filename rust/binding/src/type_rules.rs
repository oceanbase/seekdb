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

use crate::bound::{
    Assignment, AssignmentValue, BoundParameter, ComparisonType, BoundExpr, BoundColumnRef,
    same_comparison_type,
};
use ::types::{LogicalType, LogicalTypeId};
use charset::TextCollation;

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
    constrain_parameter(lower, subject_type.clone());
    constrain_parameter(upper, subject_type);
    Some([
        comparison_type(subject, lower),
        comparison_type(subject, upper),
    ])
}

fn common_input_type<'a>(inputs: impl IntoIterator<Item = &'a BoundExpr>) -> Option<LogicalType> {
    let mut types = inputs
        .into_iter()
        .filter(|input| !matches!(input, BoundExpr::Null))
        .map(comparison_input_type);
    let first = types.next().flatten()?;
    types.all(|logical_type| logical_type.as_ref() == Some(&first)).then_some(first)
}

fn constrain_parameter(expression: &mut BoundExpr, expected_type: Option<LogicalType>) {
    if let BoundExpr::Parameter(BoundParameter::Prepare { expected, .. }) = expression {
        *expected = expected_type;
    }
}

fn comparison_input_type(expression: &BoundExpr) -> Option<LogicalType> {
    expression
        .try_return_type()
        .filter(|t| t.id() != LogicalTypeId::Null)
        .cloned()
}

pub(crate) fn bind_assignment(
    column: crate::CatalogColumnId,
    declared_type: ::types::ColumnDesc,
    mut value: AssignmentValue,
) -> Option<Assignment> {
    let target_type = declared_type.logical_type;
    if let AssignmentValue::Scalar(expression) = &mut value {
        constrain_parameter(expression, Some(target_type.clone()));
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
        Some(LogicalType::varbinary(
            ::types::LogicalType::MAX_VARBINARY_BYTES,
        )),
    );
}

pub(crate) fn bind_integer_parameter(expression: &mut BoundExpr) {
    constrain_parameter(expression, Some(LogicalType::I64));
}

pub(crate) fn string_parameter_type(collation: Option<TextCollation>) -> Option<LogicalType> {
    crate::types::string(LogicalTypeId::Varchar, i32::from(u16::MAX), collation)
}

pub(crate) fn bind_string_parameter(expression: &mut BoundExpr, collation: Option<TextCollation>) {
    let expected = string_parameter_type(collation);
    constrain_parameter(expression, expected);
}

type RankedCollation = (Option<TextCollation>, Option<u8>);

/// Only text and raw bytes can differ. An equally strong byte operand wins.
pub(crate) fn merge_string_collation(
    left: RankedCollation, right: RankedCollation,
) -> Option<RankedCollation> {
    if left.0 == right.0 {
        return Some((left.0, left.1.zip(right.1).map(|(l, r)| l.min(r))));
    }
    match left.1?.cmp(&right.1?) {
        std::cmp::Ordering::Less => Some(left),
        std::cmp::Ordering::Greater => Some(right),
        std::cmp::Ordering::Equal => Some((None, left.1)),
    }
}

fn expression_text_collation(operand: &BoundExpr) -> Option<TextCollation> {
    match operand {
        BoundExpr::Parameter(BoundParameter::Prepare { expected, .. }) => expected.as_ref()?,
        _ => operand.try_return_type()?,
    }.text_collation()
}

pub(crate) fn common_text_collation<'a>(
    operands: impl IntoIterator<Item = &'a BoundExpr>,
) -> Option<TextCollation> {
    let mut text = operands.into_iter().filter(|operand| !crate::set::is_null_output(operand));
    let first = expression_text_collation(text.next()?)?;
    text.all(|operand| expression_text_collation(operand) == Some(first)).then_some(first)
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

pub(crate) fn comparable_columns(left: &BoundColumnRef, right: &BoundColumnRef) -> bool {
    let (left, right) = (
        &left.descriptor().logical_type,
        &right.descriptor().logical_type,
    );
    same_comparison_type(left, right) || enum_set_comparison(left.id(), right.id())
}

fn enum_set_comparison(left: LogicalTypeId, right: LogicalTypeId) -> bool {
    // Explicit predicates use the operator's coercion of labels or numeric values.
    let comparable = |other: LogicalTypeId| {
        other.is_enum_or_set()
            || other.is_numeric()
            || matches!(other, LogicalTypeId::Char | LogicalTypeId::Varchar)
    };
    (left.is_enum_or_set() && comparable(right)) || (right.is_enum_or_set() && comparable(left))
}

fn comparable_expressions(left: &BoundExpr, right: &BoundExpr) -> bool {
    let compatible_text = common_text_collation([left, right]).is_some();
    let (Some(left), Some(right)) = (left.operand_type(), right.operand_type()) else {
        return true;
    };
    same_comparison_type(left, right)
        || enum_set_comparison(left.id(), right.id())
        || compatible_text
        || (left.id().is_numeric() && right.id().is_numeric())
        || (left.id() == right.id()
            && left.collation() == right.collation()
            && matches!(left.id(), LogicalTypeId::Varchar | LogicalTypeId::Char))
        || (left.id() == right.id()
            && matches!(
                left.id(),
                LogicalTypeId::Time
                    | LogicalTypeId::DateTime
                    | LogicalTypeId::Timestamp
            ))
        || (left.binary_width().is_some() && right.binary_width().is_some())
}
