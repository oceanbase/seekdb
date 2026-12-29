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

//! Move single-relation WHERE and inner JOIN terms to base inputs. Keep the
//! column identities in the enclosing join scope until physical slot binding.

use super::predicate::{join_key, restriction};
use super::{PlanRule, bounds, disjunction};
use crate::{JoinScope, LogicalOperator, Unsupported, logical_plan::join::Spine};

pub struct PredicatePushDown;

impl PlanRule for PredicatePushDown {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        let Some((join_scope, input)) = node.join_input() else {
            return Ok(());
        };
        let n = match join_scope {
            // The two-input comma planner compares both orientations,
            // including point lookups that need the complete WHERE list.
            JoinScope::Fixed | JoinScope::Ordered(_) | JoinScope::Comma(2) => return Ok(()),
            JoinScope::Explicit(n) | JoinScope::Comma(n) => *n,
        };
        let mut empty = Vec::new();
        let (tree, predicates, filtered) = match input.as_mut() {
            LogicalOperator::Filter { input, predicates } => (input.as_mut(), predicates, true),
            tree => (tree, &mut empty, false),
        };
        // Never move a predicate past a volatile or potentially throwing
        // condition. Validate the entire chain before moving the first term.
        if !predicates.iter().all(|p| disjunction::safe(p, n)) {
            return Ok(());
        }
        let Some(mut spine) = Spine::borrow(tree, n) else {
            return Ok(());
        };
        // Composite keys need joint estimates. Keep their fixed columns
        // visible to the foreign-key path instead of costing each key alone.
        let mut keyed = predicates.iter().any(join_key);
        for on in &spine.joins {
            if on.is_empty() {
                continue;
            }
            let mut keys = 0;
            for term in on.iter() {
                if join_key(term) {
                    keys += 1;
                } else if restriction(term).is_none_or(|i| i >= n) {
                    return Ok(());
                }
            }
            if keys != 1 {
                return Ok(());
            }
            keyed = true;
        }
        if !keyed
            || spine
                .tables
                .iter()
                .any(|t| !matches!(t, LogicalOperator::Scan { .. }))
        {
            return Ok(());
        }
        // Infer only inside the same validated inner-join scope as pushdown.
        let inferred = bounds::implied(
            predicates
                .iter()
                .chain(spine.joins.iter().flat_map(|on| on.iter())),
        );
        let mut push = |slot: usize, term| {
            let leaf = &mut *spine.tables[slot];
            if let LogicalOperator::Filter { predicates, .. } = leaf {
                predicates.push(term);
            } else {
                *leaf = LogicalOperator::Filter {
                    input: Box::new(std::mem::replace(leaf, LogicalOperator::OneRow)),
                    predicates: vec![term],
                };
            }
        };
        let local_on = spine
            .joins
            .into_iter()
            .flat_map(|on| on.extract_if(.., |p| !join_key(p)));
        for term in std::mem::take(predicates)
            .into_iter()
            .chain(local_on)
            .chain(inferred)
        {
            if let Some(slot) = restriction(&term) {
                push(slot, term);
            } else if let Some(residual) = disjunction::push(term, &mut push) {
                predicates.push(residual);
            }
        }
        if filtered && predicates.is_empty() {
            **input = std::mem::replace(tree, LogicalOperator::OneRow);
        }
        Ok(())
    }
}
