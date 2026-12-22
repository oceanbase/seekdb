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

//! Structural and predicate rewrites over bound plans.

mod predicate;
mod pushdown;
mod rules;
mod tree;

pub use predicate::{Phase, Pipeline, PredicateRule};
pub use pushdown::PredicatePushDown;
pub use rules::{ColumnOnLeft, FoldIntegerKeys, PruneRanges};
pub use tree::{PlanRule, Traversal};

use crate::{LogicalPlan, Unsupported};

pub(crate) fn rewrite(
    plan: &mut LogicalPlan<'_>,
    predicates: &Pipeline,
    rules: &[&dyn PlanRule],
) -> Result<(), Unsupported> {
    plan.apply_rule(predicates)?;
    for &rule in rules {
        plan.apply_rule(rule)?;
    }
    Ok(())
}

impl PlanRule for Pipeline {
    fn rewrite(&self, node: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        if let LogicalPlan::Filter { predicates, .. } = node {
            self.run(predicates);
        }
        Ok(())
    }
}
