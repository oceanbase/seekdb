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
pub struct FoldIntegerKeys(pub fn(&Expr) -> Option<i64>);

impl PredicateRule for FoldIntegerKeys {
    fn order(&self) -> (Phase, u8) {
        (Phase::Simplify, 0)
    }

    fn is_idempotent(&self) -> bool {
        true
    }

    fn apply(&self, predicate: &mut Predicate) -> bool {
        fn constant(expr: &Expr) -> bool {
            use sql_types::postgres::builtins::{operator, OperatorName};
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
                            && matches!(op.name, OperatorName::Symbol("+" | "-" | "*"))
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
            || !expr.try_return_type().is_some_and(|t| t.is_signed_integer())
        {
            return false;
        }
        let Some(value) = (self.0)(expr) else {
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

/// Only exchange an integer literal with a signed integer column. The resolved
/// comparison determines direction, regardless of the operator's SQL spelling.
pub struct ColumnOnLeft;

impl PredicateRule for ColumnOnLeft {
    fn order(&self) -> (Phase, u8) {
        (Phase::Normalize, 0)
    }

    fn is_idempotent(&self) -> bool {
        true
    }

    fn apply(&self, predicate: &mut Predicate) -> bool {
        let Predicate::Compare {
            operator,
            comparison_type: query::ComparisonType::Value,
            left,
            right,
        } = predicate
        else {
            return false;
        };
        if !matches!(left, Expr::SignedInteger { .. })
            || !matches!(right, Expr::Column(c) if c.descriptor().sql_type.is_signed_integer())
        {
            return false;
        }
        let Some(comparison) = crate::access::key_comparison(*operator) else {
            return false;
        };
        *operator = query::ComparisonOperator::Native(match comparison {
            Comparison::Lt => Comparison::Gt,
            Comparison::Le => Comparison::Ge,
            Comparison::Gt => Comparison::Lt,
            Comparison::Ge => Comparison::Le,
            same @ (Comparison::Eq | Comparison::Ne | Comparison::NullSafeEq) => same,
        });
        std::mem::swap(left, right);
        true
    }
}

/// Keep the strongest original lower and upper comparisons per column.
/// Restrict this pass to simple integer filters so dropping an earlier
/// condition cannot expose an error or a volatile expression.
pub struct PruneRanges;

impl PlanRule for PruneRanges {
    fn rewrite(&self, node: &mut crate::LogicalPlan<'_>) -> Result<(), crate::Unsupported> {
        use query::{ColumnRef, ComparisonType};
        let crate::LogicalPlan::Filter { predicates, .. } = node else { return Ok(()) };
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
            } = p else { return Ok(()) };
            if !var.column_type.sql_type.is_signed_integer() {
                return Ok(());
            }
            let Some(column) = var.catalog_id() else { return Ok(()) };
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
            let entry = best.entry((var.relation.0, column.0, lower)).or_insert((score, index));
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
