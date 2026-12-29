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

mod block;
mod bounds;
mod conjunction;
mod disjunction;
mod having;
mod order;
mod outer;
mod predicate;
mod push_down;
mod rules;
mod tree;

pub use block::BlockSemantics;
pub(crate) use block::hidden_targets;
pub(crate) use bounds::incompatible;
pub use conjunction::SimplifyConjunctions;
pub use disjunction::FactorDisjunctions;
pub use having::PushDownHaving;
pub use order::SimplifyOrder;
pub use outer::ReduceOuterJoins;
pub(crate) use predicate::{fixed_column, join_key};
pub use predicate::{Phase, Pipeline, PredicateRule};
pub use push_down::PredicatePushDown;
pub use rules::{FoldIntegerKeys, PruneRanges};
pub use tree::{PlanRule, Traversal};

use crate::{LogicalPlan, Unsupported};

/// Register once and reuse the rules across statements. Each pass runs
/// on the entire owned tree, including plans referenced by scalar probes.
pub struct Optimizer {
    pub predicates: Pipeline,
    pub plan_rules: Vec<&'static dyn PlanRule>,
}

impl Optimizer {
    pub fn new(fold: &'static FoldIntegerKeys) -> Self {
        Self {
            predicates: Pipeline::new(vec![fold]),
            plan_rules: vec![
                &PushDownHaving,
                &FactorDisjunctions,
                &ReduceOuterJoins,
                &PredicatePushDown,
                &SimplifyConjunctions,
                &PruneRanges,
                &SimplifyOrder,
            ],
        }
    }

    /// Joined updates and deletes depend on the original target row
    /// identity. Leave their predicate placement to the write planner.
    pub fn for_write(fold: &'static FoldIntegerKeys) -> Self {
        Self {
            predicates: Pipeline::new(vec![fold]),
            plan_rules: vec![&PruneRanges],
        }
    }

    pub fn rewrite(&self, plan: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        plan.apply_rule(&self.predicates)?;
        for &rule in &self.plan_rules {
            plan.apply_rule(rule)?;
        }
        Ok(())
    }
}

impl PlanRule for Pipeline {
    fn rewrite(&self, node: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        if let LogicalPlan::Filter { predicates, .. } = node {
            self.run(predicates);
        }
        Ok(())
    }
}
