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

//! Move safe comparisons to their owning scan within a plain inner join.
use super::{PlanRule, Traversal};
use crate::{LogicalPlan, Unsupported};
use query::{ColumnRef, ComparisonType, Expr, JoinKind, Predicate, RelationIndex};

/// Split local WHERE comparisons from the residual above a left-deep inner join.
/// Keep ON conditions in their original scope for join validation and search.
pub struct PredicatePushDown;

pub(crate) fn local_relation(predicate: &Predicate) -> Option<RelationIndex> {
    match predicate {
        Predicate::Compare {
            comparison_type: ComparisonType::Value,
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            ..
        } if v.column_type.sql_type.is_signed_integer() => Some(v.relation),
        _ => None,
    }
}

impl PlanRule for PredicatePushDown {
    fn traversal(&self) -> Traversal {
        Traversal::TopDown
    }

    fn rewrite(&self, node: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        use LogicalPlan::{Filter, Join, Scan};
        let Filter { input, predicates } = node else {
            return Ok(());
        };
        if !matches!(**input, Join { .. }) {
            return Ok(());
        }
        // Validate the whole chain before moving anything. In particular, a
        // later RIGHT JOIN can null-extend an otherwise safe inner prefix.
        let mut base = input.as_ref();
        while let Join {
            left,
            right,
            kind: JoinKind::Inner,
            ..
        } = base
        {
            if !matches!(**right, Scan { .. }) {
                return Ok(());
            }
            base = left;
        }
        if !matches!(base, Scan { .. }) {
            return Ok(());
        }

        let mut child = input.as_mut();
        while let Join { left, right, .. } = child {
            push_to_scan(right, predicates);
            child = left;
        }
        push_to_scan(child, predicates);
        if predicates.is_empty() {
            *node = std::mem::replace(input.as_mut(), LogicalPlan::OneRow);
        }
        Ok(())
    }
}

fn push_to_scan(scan: &mut LogicalPlan<'_>, filters: &mut Vec<Predicate>) {
    let LogicalPlan::Scan { relation, .. } = scan else {
        return;
    };
    let predicates: Vec<_> = filters
        .extract_if(.., |p| {
            let Predicate::Compare { operator, .. } = p else {
                return false;
            };
            let operator = *operator;
            local_relation(p) == Some(*relation) && crate::access::key_comparison(operator).is_some()
        })
        .collect();
    if !predicates.is_empty() {
        *scan = LogicalPlan::Filter {
            input: Box::new(std::mem::replace(scan, LogicalPlan::OneRow)),
            predicates,
        };
    }
}
