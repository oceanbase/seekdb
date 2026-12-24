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
mod rules;
mod tree;

pub use predicate::{Phase, Pipeline, PredicateRule};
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
            plan_rules: vec![&PruneRanges],
        }
    }

    pub fn optimize<'sql>(
        &self,
        query: query::Query<'sql>,
    ) -> Result<crate::OptimizedQuery<'sql>, Unsupported> {
        let mut result = crate::optimize(query)?;
        result.plan.apply_rule(&self.predicates)?;
        for &rule in &self.plan_rules {
            result.plan.apply_rule(rule)?;
        }
        Ok(result)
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
