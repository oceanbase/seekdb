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

//! Policy for omitting a full query and retaining scalar expressions.
//! This is deliberately independent of which operations the executor compiles.

use physical_expr::{
    PhysicalExpr, PhysicalExprKind as Kind, PreparedComparison, PreparedExpression,
    PreparedSubjectComparison,
};
use sql_types::{
    postgres::routines::{routine, SessionFunction, Volatility},
    SqlType,
};
use std::sync::Arc;

/// The analyzed query determines the required execution environment.
/// Optimization may remove a call but cannot relax that requirement.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScalarMode {
    Immutable,
    Statement,
}

impl ScalarMode {
    pub(super) fn prepare(
        self, root: &Arc<PhysicalExpr>, types: &[Option<SqlType>],
        memo_slots: usize, sources: &[usize],
    ) -> Option<PreparedExpression> {
        match self {
            Self::Immutable => prepare_scalar(root, types, memo_slots, sources),
            Self::Statement => {
                if !root.all_nodes(&statement_node) {
                    return None;
                }
                PreparedExpression::prepare_projection(root, types, memo_slots, sources)
            }
        }
    }
}

// A stored scalar still dispatches through the normal SQL function services.
// Table access, record layouts, polymorphism and SRFs keep their full plan.
fn statement_node(node: &PhysicalExpr) -> bool {
    match node.kind() {
        Kind::SessionCall { function: SessionFunction::Stored(call), fields, .. } =>
            fields.is_empty() && !call.returns_set && !node.returns_set()
                && call.types == Default::default() && node.result_type().builtin().is_some(),
        _ => immutable(node),
    }
}

pub(crate) fn prepare_scalar(
    root: &Arc<PhysicalExpr>,
    types: &[Option<SqlType>],
    memo_slots: usize,
    sources: &[usize],
) -> Option<PreparedExpression> {
    if !root.all_nodes(&immutable) {
        return None;
    }
    PreparedExpression::prepare_projection(root, types, memo_slots, sources)
}

// A comparison can hide a procedure and an implicit cast. Admit
// only built-ins whose volatility is known without a session.
fn immutable_function(function: &sql_function::FunctionInfo) -> bool {
    routine(function.oid()).is_some_and(|routine| routine.volatility == Volatility::Immutable)
}
fn comparison(operator: &PreparedComparison) -> bool {
    match operator {
        PreparedComparison::Native(..) => true,
        PreparedComparison::Catalog(function) => immutable_function(function),
        PreparedComparison::UserComparison(_) => false,
    }
}
fn subject(operator: &PreparedSubjectComparison) -> bool {
    comparison(&operator.comparison)
        && operator.cast.as_ref().is_none_or(|cast| {
            cast.target.builtin().is_some()
                && cast.function.as_deref().is_none_or(immutable_function)
        })
}

pub(super) fn immutable(node: &PhysicalExpr) -> bool {
    if node.result_type().builtin().is_none() {
        return false;
    }
    match node.kind() {
        Kind::Input(_) | Kind::Parameter { .. } => true,
        Kind::Call {
            volatility: Volatility::Immutable,
            ..
        } if !node.returns_set() => true,
        Kind::Case {
            selector: Some(selector),
            ..
        } if selector.comparisons.iter().all(subject) => true,
        Kind::Between { operators, .. } if operators.iter().all(subject) => true,
        Kind::NullIf(operator, ..)
        | Kind::In {
            index: None,
            operator,
            ..
        } if comparison(operator) => true,
        Kind::AssignSqlValue { input, target } if input.result_type() == target => true,
        Kind::Constant(_)
        | Kind::NativeCompare(..)
        | Kind::MinMax { .. }
        | Kind::Case { selector: None, .. }
        | Kind::FirstNonNull { .. }
        | Kind::And(_)
        | Kind::Or(_)
        | Kind::Not(_)
        | Kind::Truth(_)
        | Kind::IsTruth { .. }
        | Kind::IsNull(_)
        | Kind::IsNotNull(_)
        | Kind::BinaryCast { .. }
        | Kind::CastInteger { .. } => true,
        _ => false,
    }
}

impl<T, I> super::CompiledQuery<T, I> {
    /// Scope the retained plan to operators whose complete dependency
    /// set is a single ordinary scan or the one-row input. Custom plans,
    /// CTEs, partitions, additional scans and catalog calls replan normally.
    pub(crate) fn generic_read(&self) -> Option<(Option<&T>, usize)> {
        use physical_plan::{Operator, PrimaryScan, Projection, ProjectionItem, ScanAccess};
        if self.expanded
            || self.locks_rows
            || self.retained_ctes.is_some()
            || self.timeout_hint_us.is_some()
        {
            return None;
        }
        let expression = |expr: &PhysicalExpr| {
            if !expr.all_nodes(&immutable) {
                return None;
            }
            expr.prepare_program();
            Some(expr.retained_bytes())
        };
        let mut bytes = size_of::<Self>()
            + self.plan.output.heap_bytes()
            + self.parameter_types.len() * size_of::<(usize, SqlType)>();
        for col in &self.columns {
            if col.procedure_labels.is_some() {
                return None;
            }
            bytes += size_of_val(col)
                + col.schema.capacity()
                + col.table.capacity()
                + col.original_table.capacity()
                + col.name.capacity()
                + col.original_name.capacity();
        }
        let mut node = &self.plan.root;
        loop {
            bytes += size_of_val(node);
            node = match node {
                Operator::Projection { input, expressions } => {
                    if let Projection::Expressions { items, .. } = expressions {
                        bytes += size_of_val(items.as_slice());
                        for item in items {
                            bytes += match item {
                                ProjectionItem::Forward(_) => 0,
                                ProjectionItem::Constant(value) => value.retained_payload_bytes(),
                                ProjectionItem::Compute { expr, .. } => expression(expr)?,
                            };
                        }
                    }
                    input
                }
                Operator::Filter { input, predicates } => {
                    for predicate in predicates {
                        bytes += size_of_val(predicate) + expression(predicate)?;
                    }
                    input
                }
                Operator::Sort {
                    input,
                    input_layout,
                    keys,
                    ..
                } => {
                    bytes += size_of_val(keys.as_slice()) + input_layout.heap_bytes();
                    input
                }
                Operator::OneRow => return Some((None, bytes)),
                Operator::Scan {
                    table,
                    access: ScanAccess::Table(PrimaryScan::Serial(_)),
                } => return Some((Some(table), bytes)),
                _ => return None,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use physical_expr::{CaseSelector, IntegerMembership};
    use sql_types::Oid;
    use values::ScalarValue;

    #[test]
    fn implicit_user_operators_need_the_full_query_context() {
        let ty = Oid::INT4.sql_type();
        let literal = PhysicalExpr::constant(ScalarValue::integer(2), ty.clone());
        let user = PreparedComparison::UserComparison(Oid(99_999));
        let choice = PhysicalExpr::try_new(
            Kind::Case {
                selector: Some(CaseSelector {
                    input: literal.clone(),
                    comparisons: Box::new([user.clone().into()]),
                }),
                arms: vec![(literal.clone(), literal.clone())],
                otherwise: None,
                text_type: None,
            },
            ty,
        )
        .unwrap();
        assert!(prepare_scalar(&choice, &[], 0, &[]).is_none());
        let members = vec![literal.clone()];
        let index = IntegerMembership::prepare(Oid(99_999), &members).unwrap();
        let membership = PhysicalExpr::try_new(
            Kind::In {
                index: Some(index),
                operator: user,
                input: literal,
                members,
                all: false,
            },
            Oid::BOOL.sql_type(),
        )
        .unwrap();
        assert!(prepare_scalar(&membership, &[], 0, &[]).is_none());
    }
}
