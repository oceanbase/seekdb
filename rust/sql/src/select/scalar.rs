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

//! Policy for omitting a full query and for retaining built-in expressions.
//! This is deliberately independent of which operations the executor compiles.

use physical_expr::{
    PhysicalExpr, PhysicalExprKind as Kind, PreparedComparison, PreparedExpression,
    PreparedSubjectComparison,
};
use sql_types::{
    postgres::routines::{routine, Volatility},
    SqlType,
};
use std::sync::Arc;

pub(crate) fn prepare_scalar(
    root: &Arc<PhysicalExpr>,
    types: &[Option<SqlType>],
    memo_slots: usize,
) -> Option<PreparedExpression> {
    if !root.all_nodes(&immutable) {
        return None;
    }
    PreparedExpression::prepare_projection(root, types, memo_slots)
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
        assert!(prepare_scalar(&choice, &[], 0).is_none());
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
        assert!(prepare_scalar(&membership, &[], 0).is_none());
    }
}
