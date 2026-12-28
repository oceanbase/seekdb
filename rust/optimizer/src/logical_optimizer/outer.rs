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

//! Reduce null extensions before predicate placement and join search.

use super::predicate::column;
use super::PlanRule;
use crate::{logical_plan::join::plain_scan, JoinScope, LogicalPlan, Unsupported};
use query::{Comparison, ComparisonType, Expr, JoinKind, LogicalOperator, Predicate};

pub struct ReduceOuterJoins;

fn relation(expr: &Expr) -> Option<u64> {
    let (slot, _) = column(expr)?;
    1u64.checked_shl(slot.try_into().ok()?)
}

// A set bit means the test cannot be TRUE if this relation is null-extended.
// None excludes calls and other tests whose evaluation could be observable.
fn required(test: &Predicate) -> Option<u64> {
    match test {
        Predicate::Compare {
            left,
            right,
            operator,
            comparison_type: ComparisonType::Value,
        } if test.is_immutable() => {
            if crate::access::key_comparison(*operator)? == Comparison::NullSafeEq {
                return None;
            }
            let rhs = match right {
                Expr::SignedInteger { .. } => 0,
                other => relation(other)?,
            };
            Some(relation(left)? | rhs)
        }
        Predicate::NullTest {
            operand,
            row_width: None,
            negated,
        } => {
            let bit = relation(operand)?;
            Some(if *negated { bit } else { 0 })
        }
        Predicate::Logical { operator, operands } if !operands.is_empty() => {
            let initial = match operator {
                LogicalOperator::And => 0,
                LogicalOperator::Or => u64::MAX,
                LogicalOperator::Xor => return None,
            };
            operands.iter().try_fold(initial, |mask, term| {
                let Expr::Predicate(p) = term else {
                    return None;
                };
                let bits = required(p)?;
                Some(if *operator == LogicalOperator::And {
                    mask | bits
                } else {
                    mask & bits
                })
            })
        }
        _ => None,
    }
}

fn requirements(tests: &[Predicate]) -> Option<u64> {
    tests
        .iter()
        .try_fold(0, |mask, p| Some(mask | required(p)?))
}

impl PlanRule for ReduceOuterJoins {
    fn rewrite(&self, node: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        let LogicalPlan::Project {
            join_scope: JoinScope::Explicit(n),
            input,
            ..
        } = node
        else {
            return Ok(());
        };
        if !(2..=64).contains(n) {
            return Ok(());
        }
        let (tree, required) = match input.as_mut() {
            LogicalPlan::Filter { input, predicates } => {
                let Some(mask) = requirements(predicates) else {
                    return Ok(());
                };
                (input.as_mut(), mask)
            }
            tree => (tree, 0),
        };
        reduce(tree, *n, required);
        Ok(())
    }
}

// For a left-deep chain, [0, n-1) is the left input and n-1 is the right.
// Validate all scans and conditions before committing changes on the way up.
fn reduce(tree: &mut LogicalPlan<'_>, n: usize, required: u64) -> bool {
    use JoinKind::*;
    if n == 1 {
        return plain_scan(tree, 0);
    }
    let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = tree
    else {
        return false;
    };
    // A cross product can carry a pulled-up lateral guard. Keep its boundary.
    if conditions.is_empty() || !on_probes.is_empty() || !plain_scan(right, n - 1) {
        return false;
    }
    let Some(on) = requirements(conditions) else {
        return false;
    };
    let bit = 1u64 << (n - 1);
    let needs_left = required & (bit - 1) != 0;
    let needs_right = required & bit != 0;
    let next = match *kind {
        Left if needs_right => Inner,
        Right if needs_left => Inner,
        Full if needs_left && needs_right => Inner,
        Full if needs_left => Left,
        Full if needs_right => Right,
        Inner | Left | Right | Full => *kind,
        _ => return false,
    };
    // A surviving LEFT or FULL join can emit left rows that failed its ON.
    let inherited = if matches!(next, Inner | Right) {
        required | on
    } else {
        required
    };
    if !reduce(left, n - 1, inherited) {
        return false;
    }
    *kind = next;
    true
}
