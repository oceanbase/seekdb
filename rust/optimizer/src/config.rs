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

//! The registration point for the read optimizer. Build once, share across statements.

use crate::{
    cost, join, path,
    logical_optimizer::{
        ColumnOnLeft, FoldIntegerKeys, Pipeline, PlanRule, PredicatePushDown, PredicateRule,
        PruneRanges,
    },
};

pub struct Optimizer {
    /// After predicate normalization, run each structural rewrite in registration order.
    pub plan_rules: Vec<&'static dyn PlanRule>,
    pub predicates: Pipeline,
    /// First matching rule supplies the search key for each eligible index.
    pub index_rules: Vec<path::IndexRule>,
    /// May decline an otherwise safe left-prefix filter. Cannot bypass outer-join checks.
    /// Search and placement can both consult this policy with physical slot numbers.
    pub pushdown: fn(&query::Predicate, usize) -> bool,
    /// Called only when the catalog supplies a finite, nonnegative row estimate.
    pub scan_cost: fn(cost::ScanEstimate<'_>) -> f64,
    pub probe_cost: cost::ProbeCost,
    pub join_search: join::Search,
}

impl Optimizer {
    pub fn new(fold: &'static FoldIntegerKeys) -> Self {
        Self {
            plan_rules: vec![&PruneRanges, &PredicatePushDown],
            predicates: Pipeline::new(vec![fold, &ColumnOnLeft]),
            index_rules: vec![path::equality, path::range],
            pushdown: |_, _| true,
            scan_cost: cost::scan,
            probe_cost: cost::probe,
            join_search: join::order,
        }
    }

    pub fn with_predicate(mut self, rule: &'static dyn PredicateRule) -> Self {
        self.predicates.register(rule);
        self
    }
}
