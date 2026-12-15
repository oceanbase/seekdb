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
    Assignment, AssignmentValue, BoundParameter, ComparisonType, Expr, ColumnRef,
    same_comparison_type,
};
use ::types::{LogicalType, LogicalTypeId};
use charset::TextCollation;
use ::types::{CollationCoercibility, postgres::{Builtin, TypeRef}};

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
) -> error::Result<Option<TextCollation>> {
    let mut chosen = None;
    for value in values {
        if value.collation_coercibility() != CollationCoercibility::Explicit {
            continue;
        }
        let Some(collation) = value.try_return_type().and_then(LogicalType::collation)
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
    constrain_parameter(lower, subject_type.clone());
    constrain_parameter(upper, subject_type);
    Some([
        comparison_type(subject, lower),
        comparison_type(subject, upper),
    ])
}

fn common_input_type<'a>(inputs: impl IntoIterator<Item = &'a Expr>) -> Option<(LogicalType, TypeRef)> {
    let mut types = inputs
        .into_iter()
        .filter(|input| !matches!(input, Expr::Null))
        .map(comparison_input_type);
    let first = types.next().flatten()?;
    types.all(|ty| ty.as_ref() == Some(&first)).then_some(first)
}

fn constrain_parameter(expression: &mut Expr, ty: Option<(LogicalType, TypeRef)>) {
    if let Expr::Parameter(BoundParameter::Prepare { expected, logical_type, .. }) = expression {
        if let Some((value, inferred)) = ty {
            expected.get_or_insert(value);
            logical_type.get_or_insert(inferred);
        }
    }
}

fn comparison_input_type(expression: &Expr) -> Option<(LogicalType, TypeRef)> {
    let declaration = expression.try_return_type()?.clone();
    // An untyped parameter takes the operator argument type, without
    // the column's length modifier. varchar uses the text operators.
    let operand = crate::comparison::operand_type(expression.logical_type()?.builtin()?);
    Some((declaration, operand.type_ref()))
}

pub(crate) fn bind_assignment(
    catalog: &impl crate::catalog::CatalogSnapshot,
    column: crate::CatalogColumnId,
    declared_type: ::types::ColumnDesc,
    logical_type: Option<TypeRef>,
    mut value: AssignmentValue,
) -> error::Result<Option<Assignment>> {
    let target_type = declared_type.logical_type;
    if let AssignmentValue::Scalar(expression) = &mut value {
        if let (Some(catalog), Some(ty)) = (catalog.builtins(), logical_type) {
            // The storage assignment enforces the length without the truncation
            // that PostgreSQL permits for an explicit varchar(n) cast.
            let input = std::mem::replace(expression, Expr::Null);
            *expression = crate::overload::coerce(catalog, input, TypeRef { typmod: -1, ..ty },
                ::types::postgres::routines::Coercion::Assignment)?;
        } else {
            constrain_parameter(expression, logical_type.map(|ty| (target_type.clone(), TypeRef { typmod: -1, ..ty })));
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
    let ty = LogicalType::I64;
    constrain_parameter(expression, Some((ty, Builtin::Int8.type_ref())));
}

pub(crate) fn string_parameter_type(collation: Option<TextCollation>) -> Option<LogicalType> {
    crate::types::string(LogicalTypeId::Varchar, i32::from(u16::MAX), collation)
}

pub(crate) fn bind_string_parameter(expression: &mut Expr, collation: Option<TextCollation>) {
    let expected = string_parameter_type(collation);
    constrain_parameter(expression, expected.map(|t| (t, if collation.is_some() { Builtin::Text } else { Builtin::Bytea }.type_ref())));
}

type RankedCollation = (Option<TextCollation>, Option<u8>);

/// Equally strong bytes win over text. Two different text rules at equal
/// strength conflict; they cannot silently turn the expression into bytes.
pub(crate) fn merge_string_collation(
    left: RankedCollation, right: RankedCollation,
) -> Option<RankedCollation> {
    if left.0 == right.0 {
        return Some((left.0, left.1.zip(right.1).map(|(l, r)| l.min(r))));
    }
    if let (Some(a), Some(b)) = (left.0, right.0) {
        if a.charset() != b.charset() {
            return None; // requires an explicit conversion
        }
    }
    match left.1?.cmp(&right.1?) {
        std::cmp::Ordering::Less => Some(left),
        std::cmp::Ordering::Greater => Some(right),
        std::cmp::Ordering::Equal if left.0.is_none() || right.0.is_none() => Some((None, left.1)),
        std::cmp::Ordering::Equal => None,
    }
}

fn expression_text_collation(operand: &Expr) -> Option<TextCollation> {
    match operand {
        Expr::Parameter(BoundParameter::Prepare { expected, .. }) => expected.as_ref()?,
        _ => operand.try_return_type()?,
    }.text_collation()
}

pub(crate) fn common_text_collation<'a>(
    operands: impl IntoIterator<Item = &'a Expr>,
) -> Option<TextCollation> {
    let mut text = operands.into_iter().filter(|operand| !crate::set::is_null_output(operand));
    let ranked = |expr: &Expr| Some((Some(expression_text_collation(expr)?),
        Some(expr.collation_coercibility() as u8)));
    let first = ranked(text.next()?)?;
    text.try_fold(first, |acc, operand| merge_string_collation(acc, ranked(operand)?))?.0
}

pub(crate) fn comparison_type(left: &Expr, right: &Expr) -> ComparisonType {
    common_text_collation([left, right]).map_or(ComparisonType::Value, ComparisonType::Text)
}

pub(crate) fn membership_comparison_type(
    subject: &Expr,
    values: &[Expr],
) -> Option<ComparisonType> {
    let all = std::iter::once(subject).chain(values)
        .filter(|expr| !crate::set::is_null_output(expr));
    if all.clone().next().is_some() && all.clone().all(|expr| expression_text_collation(expr).is_some()) {
        return common_text_collation(all).map(ComparisonType::Text);
    }
    let mut comparisons = values
        .iter()
        .filter(|value| !matches!(value, Expr::Null))
        .map(|value| comparison_type(subject, value));
    let first = comparisons.next().unwrap_or_default();
    Some(if comparisons.all(|comparison| comparison == first) {
        first
    } else {
        ComparisonType::Value
    })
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

pub(crate) fn comparable_columns(left: &ColumnRef, right: &ColumnRef) -> bool {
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

fn comparable_expressions(left: &Expr, right: &Expr) -> bool {
    let compatible_text = common_text_collation([left, right]).is_some();
    let (Some(left), Some(right)) = (left.operand_type(), right.operand_type()) else {
        return true;
    };
    if left.text_collation().is_some() && right.text_collation().is_some() {
        return compatible_text;
    }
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
