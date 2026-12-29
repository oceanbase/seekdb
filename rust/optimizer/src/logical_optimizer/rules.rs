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

//! Type-preserving rewrites over resolved operations.

use super::{Phase, PlanRule, PredicateRule};
use query::{Comparison, Expr, Predicate};

/// Fold only literal integer arithmetic in search predicates. Use the bound
/// operation (which can differ from its SQL spelling) and the executor's
/// overflow rules. Failed evaluations must remain at their original site.
pub(super) struct FoldIntegerKeys;

impl PredicateRule for FoldIntegerKeys {
    fn order(&self) -> (Phase, u8) {
        (Phase::Simplify, 0)
    }

    fn is_idempotent(&self) -> bool {
        true
    }

    fn apply(&self, predicate: &mut Predicate, evaluator: &dyn crate::ExpressionEvaluator) -> bool {
        fn constant(expr: &Expr) -> bool {
            use sql_types::postgres::builtins::operator;
            match expr {
                Expr::SignedInteger { .. } => true,
                Expr::Call {
                    function: query::Function::Procedure(proc),
                    operands,
                    sql: None,
                    ..
                } => {
                    proc.operator.and_then(operator).is_some_and(|op| {
                        op.procedure.oid == proc.oid
                            && matches!(op.name.symbol(), "+" | "-" | "*")
                    }) && operands.iter().all(constant)
                }
                _ => false,
            }
        }
        let Predicate::Compare {
            left,
            right,
            comparison_type: query::ComparisonType::Value,
            ..
        } = predicate
        else {
            return false;
        };
        let expr = match (left, right) {
            (Expr::Column(_), value) | (value, Expr::Column(_)) => value,
            _ => return false,
        };
        if matches!(expr, Expr::SignedInteger { .. })
            || !constant(expr)
            || !expr
                .try_return_type()
                .is_some_and(|t| t.is_signed_integer())
        {
            return false;
        }
        let Some(value) = evaluator.constant_integer(expr) else {
            return false;
        };
        let precision = value.unsigned_abs().checked_ilog10().unwrap_or(0) as i16 + 1;
        let literal = Expr::SignedInteger {
            value,
            precision,
            length: precision + i16::from(value < 0),
        };
        if expr.sql_type() == literal.sql_type() {
            *expr = literal;
            return true;
        }
        false
    }
}

/// Keep the strongest original lower and upper comparisons per column.
/// Restrict this pass to simple integer filters so dropping an earlier
/// condition cannot expose an error or a volatile expression.
pub struct PruneRanges;

impl PlanRule for PruneRanges {
    fn rewrite(&self, node: &mut crate::LogicalOperator<'_>) -> Result<(), crate::Unsupported> {
        let crate::LogicalOperator::Filter { predicates, input } = node else {
            return Ok(());
        };
        if matches!(input.as_ref(), crate::LogicalOperator::Scan { .. }) {
            // The access path may need all original terms for index rechecks.
            return Ok(());
        }
        Self::apply(predicates)
    }
}

impl PruneRanges {
    pub fn apply(predicates: &mut Vec<Predicate>) -> Result<(), crate::Unsupported> {
        use query::{ColumnRef, ComparisonType};
        if predicates.len() < 2 {
            return Ok(());
        }
        let mut best = std::collections::BTreeMap::new();
        let mut keep = Vec::new();
        for (index, p) in predicates.iter().enumerate() {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(var)),
                right: Expr::SignedInteger { value, .. },
                operator,
                comparison_type: ComparisonType::Value,
            } = p
            else {
                return Ok(());
            };
            if var.column_type.sql_type.integer_width().is_none() {
                return Ok(());
            }
            let Some(column) = var.catalog_id() else {
                return Ok(());
            };
            // Larger scores are tighter. Widen before negating or adjusting
            // strict endpoints so i64::MIN and i64::MAX remain distinct.
            let n = i128::from(*value);
            let (lower, score) = match crate::access::key_comparison(*operator) {
                Some(Comparison::Gt) => (true, n + 1),
                Some(Comparison::Ge) => (true, n),
                Some(Comparison::Lt) => (false, -n + 1),
                Some(Comparison::Le) => (false, -n),
                Some(_) => continue,
                None => return Ok(()),
            };
            let entry = best
                .entry((var.relation.0, column.0, lower))
                .or_insert((score, index));
            if entry.1 != index {
                if keep.is_empty() {
                    keep.resize(predicates.len(), true);
                }
                let loser = if score > entry.0 {
                    std::mem::replace(entry, (score, index)).1
                } else {
                    index
                };
                keep[loser] = false;
            }
        }
        if !keep.is_empty() {
            let mut keep = keep.into_iter();
            predicates.retain(|_| keep.next().unwrap());
        }
        Ok(())
    }
}
