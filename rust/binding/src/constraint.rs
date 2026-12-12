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

use crate::{
    BindingCatalog, BoundRelation, BoundTable, ColumnScope, ConcatSyntax, BoundExpr, BindingContext, RelationId,
    ScopedTable, catalog::{ColumnVisibility, Table}, namespace::Namespace, scalar::OperandInput,
    types::ScalarType,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckKind {
    Expression,
    NotNull,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Validation {
    Unvalidated,
    Validated,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckPlan {
    Skip,
    DisabledValidated,
    Bind { optimizer_flags: u8 },
}

pub(crate) fn plan_check(
    kind: CheckKind, enabled: bool, validation: Validation, rely: bool, for_optimizer: bool,
) -> CheckPlan {
    if kind == CheckKind::Other {
        return CheckPlan::Skip;
    }
    if !for_optimizer && !enabled && validation == Validation::Validated {
        return CheckPlan::DisabledValidated;
    }
    if kind == CheckKind::NotNull
        || (!enabled && validation == Validation::Unvalidated && (!for_optimizer || !rely))
    {
        return CheckPlan::Skip;
    }
    let optimizer_flags = if for_optimizer {
        // These bits are consumed by CheckConstraintFlag in the optimizer.
        u8::from(enabled) | (u8::from(validation == Validation::Validated) << 1) | (u8::from(rely) << 2)
    } else {
        0
    };
    CheckPlan::Bind { optimizer_flags }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoredExpression {
    Index,
    Check,
    GeneratedInteger,
    GeneratedText,
    DefaultInteger,
    DefaultText,
}

pub(crate) fn bind_stored_expression(
    node: &parser::Node, table: Option<Table>, relation: usize, kind: StoredExpression, context: BindingContext<'_>,
    catalog: &impl BindingCatalog,
) -> Option<BoundExpr> {
    let table = table.map(|mut table| {
        table.columns.retain(|column| {
            column.visibility != ColumnVisibility::Hidden && !column.auto_increment
                && (kind == StoredExpression::Check || !column.generated)
        });
        ScopedTable {
            id: RelationId(relation),
            relation: BoundRelation::Table(BoundTable {
                id: table.id, version: table.version, database: Vec::new(), name: Vec::new(), alias: None,
                database_explicit: false, index_hints: None, sampling: None, snapshot: None, partitions: None,
            }),
            columns: table.columns,
            has_triggers: table.has_triggers,
            null_extended: false,
        }
    });
    let scope = Namespace::from_tables(table.as_slice());
    let input = OperandInput::read(node, context)?;
    let bound = input.bind(&scope, context, ColumnScope::FieldList, catalog).ok()??;
    let supported = match kind {
        StoredExpression::Index => match &bound {
            BoundExpr::Arithmetic(_) => supported_operand(&bound),
            BoundExpr::Numeric { function: parser::expression::NumericFunction::Abs, operands, .. } =>
                operands.iter().all(is_integer_expression),
            BoundExpr::StringEdit { .. } => is_text_expression(&bound),
            _ => false,
        },
        StoredExpression::Check => matches!(bound,
            BoundExpr::Predicate(_) | BoundExpr::Boolean(_) | BoundExpr::SignedInteger { .. })
            && supported_operand(&bound),
        StoredExpression::GeneratedInteger | StoredExpression::DefaultInteger => matches!(bound, BoundExpr::Arithmetic(_))
            && is_integer_expression(&bound),
        StoredExpression::GeneratedText | StoredExpression::DefaultText => matches!(bound,
            BoundExpr::CaseConversion { .. } | BoundExpr::Concat { .. } | BoundExpr::StringEdit { .. })
            && is_text(&bound) && is_text_expression(&bound),
    };
    supported.then_some(bound)
}

fn is_text_expression(expression: &BoundExpr) -> bool {
    use parser::expression::StringEditFunction::{Left, Right, Substring};

    match expression {
        BoundExpr::Null => true,
        BoundExpr::Column(_) | BoundExpr::Literal(_) => is_text(expression),
        BoundExpr::CaseConversion { operands, .. }
        | BoundExpr::Concat { syntax: ConcatSyntax::Function(_), operands, .. } => {
            operands.iter().all(is_text_expression)
        }
        BoundExpr::StringEdit { function: Left | Right | Substring, operands, .. } => {
            operands.split_first().is_some_and(|(value, positions)| {
                is_text_expression(value) && positions.iter().all(is_integer_expression)
            })
        }
        _ => false,
    }
}

fn is_integer_expression(expression: &BoundExpr) -> bool {
    match expression {
        BoundExpr::Null | BoundExpr::SignedInteger { .. } | BoundExpr::UnsignedInteger { .. } => true,
        BoundExpr::Column(_) => expression.scalar_type()
            .is_some_and(|ty| matches!(ty.scalar, ScalarType::Integer(_))),
        BoundExpr::Arithmetic(arithmetic) => is_integer_expression(&arithmetic.left)
            && is_integer_expression(&arithmetic.right),
        _ => false,
    }
}

fn supported_operand(expression: &BoundExpr) -> bool {
    match expression {
        BoundExpr::Null | BoundExpr::Boolean(_)
        | BoundExpr::SignedInteger { .. } | BoundExpr::UnsignedInteger { .. } => true,
        BoundExpr::Column(_) => expression.scalar_type()
            .is_some_and(|column| matches!(column.scalar, ScalarType::Integer(_) | ScalarType::Float32 | ScalarType::Float64)) || is_text(expression),
        BoundExpr::Literal(_) => is_text(expression),
        BoundExpr::StringLength { operands, .. } => operands.iter()
            .all(|operand| matches!(operand, BoundExpr::Null) || is_text(operand)),
        BoundExpr::Arithmetic(arithmetic) => [&arithmetic.left, &arithmetic.right].into_iter()
            .all(|operand| !is_text(operand) && supported_operand(operand)),
        BoundExpr::Predicate(predicate) => !predicate.any_operand(|operand| !supported_operand(operand)),
        _ => false,
    }
}

fn is_text(expression: &BoundExpr) -> bool {
    expression.scalar_type().is_some_and(|ty| matches!(ty.scalar,
        ScalarType::Character | ScalarType::Varchar | ScalarType::HexString
        | ScalarType::TinyText | ScalarType::Text | ScalarType::MediumText | ScalarType::LongText))
}

#[cfg(test)]
mod tests {
    use super::{CheckKind, CheckPlan, Validation, plan_check};

    #[test]
    fn disabled_validated_constraints_reject_writes_before_skipping_not_null() {
        for kind in [CheckKind::Expression, CheckKind::NotNull] {
            assert_eq!(plan_check(kind, false, Validation::Validated, false, false),
                       CheckPlan::DisabledValidated);
        }
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Validated, false, true),
                   CheckPlan::Bind { optimizer_flags: 2 });
        assert_eq!(plan_check(CheckKind::NotNull, false, Validation::Validated, false, true),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Other, false, Validation::Validated, false, false),
                   CheckPlan::Skip);
    }

    #[test]
    fn unvalidated_disabled_checks_only_reach_the_optimizer_when_reliable() {
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, true, false),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, false, true),
                   CheckPlan::Skip);
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Unvalidated, true, true),
                   CheckPlan::Bind { optimizer_flags: 4 });
        assert_eq!(plan_check(CheckKind::Expression, true, Validation::Validated, true, true),
                   CheckPlan::Bind { optimizer_flags: 7 });
        assert_eq!(plan_check(CheckKind::Expression, false, Validation::Other, false, false),
                   CheckPlan::Bind { optimizer_flags: 0 });
    }
}
