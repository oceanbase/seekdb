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

//! Move simple single-relation WHERE terms to their base inputs. Keep the
//! column identities in the enclosing join scope until physical slot binding.

use super::PlanRule;
use crate::{logical_plan::join::Spine, JoinScope, LogicalOperator, Unsupported};
use query::{ColumnRef, Expr, Predicate};

pub struct PredicatePushDown;

fn column(expr: &Expr) -> Option<usize> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    (v.column_type.sql_type.is_signed_integer() && v.catalog_id().is_some()).then_some(v.relation.0)
}

fn local(test: &Predicate) -> Option<usize> {
    let Predicate::Compare {
        left,
        right: Expr::SignedInteger { .. },
        operator,
        ..
    } = test
    else {
        return None;
    };
    crate::access::key_comparison(*operator)?;
    if !test.is_immutable() {
        return None;
    }
    column(left)
}

fn join_key(test: &Predicate) -> bool {
    matches!(test, Predicate::Compare { left, right, operator, .. }
        if column(left).zip(column(right)).is_some_and(|(a, b)| a != b)
            && crate::access::key_comparison(*operator) == Some(query::Comparison::Eq) && test.is_immutable())
}

impl PlanRule for PredicatePushDown {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        let LogicalOperator::Project {
            join_scope, input, ..
        } = node
        else {
            return Ok(());
        };
        let n = match join_scope {
            // The two-input comma planner compares both orientations,
            // including point lookups that need the complete WHERE list.
            JoinScope::Fixed | JoinScope::Ordered(_) | JoinScope::Comma(2) => return Ok(()),
            JoinScope::Explicit(n) | JoinScope::Comma(n) => *n,
        };
        let LogicalOperator::Filter {
            input: tree,
            predicates,
        } = input.as_mut()
        else {
            return Ok(());
        };
        // Never move a predicate past a volatile or potentially throwing
        // condition. Validate the entire chain before moving the first term.
        if !predicates.iter().any(|p| local(p).is_some())
            || !predicates
                .iter()
                .all(|p| join_key(p) || local(p).is_some_and(|slot| slot < n))
        {
            return Ok(());
        }
        let Some(mut spine) = Spine::borrow(tree, n) else {
            return Ok(());
        };
        // Composite keys need joint estimates. Keep their fixed columns
        // visible to the foreign-key path instead of costing each key alone.
        if !(predicates.iter().any(join_key) || spine.joins.iter().any(|on| !on.is_empty()))
            || spine
                .joins
                .iter()
                .any(|on| on.len() > 1 || !on.iter().all(join_key))
            || spine
                .tables
                .iter()
                .any(|t| !matches!(t, LogicalOperator::Scan { .. }))
        {
            return Ok(());
        }
        for term in std::mem::take(predicates) {
            let Some(slot) = local(&term) else {
                predicates.push(term);
                continue;
            };
            let leaf = &mut *spine.tables[slot];
            if let LogicalOperator::Filter { predicates, .. } = leaf {
                predicates.push(term);
            } else {
                *leaf = LogicalOperator::Filter {
                    input: Box::new(std::mem::replace(leaf, LogicalOperator::OneRow)),
                    predicates: vec![term],
                };
            }
        }
        if predicates.is_empty() {
            **input = std::mem::replace(tree.as_mut(), LogicalOperator::OneRow);
        }
        Ok(())
    }
}
