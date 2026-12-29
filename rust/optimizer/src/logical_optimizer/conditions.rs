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

//! Immutable predicate facts shared by logical rules and plan generation.

use crate::access;
use query::{ColumnRef, Expr, Predicate};

/// Simple column null checks have no operator evaluation cost. Test
/// them first, preserving source order among equal-cost restrictions.
pub fn order_scan_filters(filters: &mut [Predicate]) {
    if filters.iter().all(Predicate::is_immutable) {
        filters.sort_by_key(|p| {
            !matches!(
                p,
                Predicate::NullTest {
                    operand: Expr::Column(ColumnRef::Column(_)),
                    ..
                }
            )
        });
    }
}

/// Conflicting integer equalities cannot both be true for the same
/// immutable expression, including when that expression evaluates to NULL.
pub fn contradiction(tests: &[Predicate]) -> bool {
    if !tests.iter().all(Predicate::is_immutable) {
        return false;
    }
    fn equality(p: &Predicate) -> Option<(&Expr, i64)> {
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = p
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let (expr, value) = match (left, right) {
            (e, Expr::SignedInteger { value, .. }) | (Expr::SignedInteger { value, .. }, e) => {
                (e, *value)
            }
            _ => return None,
        };
        expr.sql_type()?
            .is_signed_integer()
            .then_some((expr, value))
    }

    if tests.iter().any(|p| {
        matches!(p, Predicate::Truth(e) if e.is_null_literal() || matches!(e, Expr::Boolean(false))
            || matches!(e, Expr::Call { function: query::Function::Cast, operands, .. }
                if matches!(operands.as_ref(), [Expr::Null])))
    }) {
        return true;
    }
    // A strict comparison cannot be true when either input is NULL.
    // Only direct columns and built-in comparisons justify the proof.
    for test in tests.iter().take(64) {
        let Predicate::NullTest { row_width: None,
            operand: column @ Expr::Column(query::ColumnRef::Column(_)),
            negated: false,
        } = test
        else {
            continue;
        };
        if tests.iter().any(|p| matches!(p, Predicate::Compare{operator,left,right,..}
            if (left==column || right==column)
                && access::key_comparison(*operator).is_some_and(|op|op!=query::Comparison::NullSafeEq))) {
            return true;
        }
    }
    // Bound the pair comparison work for long conjunctions.
    let mut equalities = Vec::new();
    for (expr, value) in tests.iter().filter_map(equality).take(64) {
        if equalities
            .iter()
            .any(|&(prev, n)| n != value && prev == expr)
        {
            return true;
        }
        equalities.push((expr, value));
    }
    false
}
