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

//! Orchestrate each block. Keep eligibility and cost decisions in the owning modules.

mod best;
mod block;
pub mod cost;
pub mod join;
pub(crate) mod scan;
mod source;
mod subquery;

use self::block::Block;
use crate::{plan::OptimizedPlan, LogicalPlan, Optimizer, PlanCatalog};

pub fn optimize<'sql, C: PlanCatalog>(
    query: query::Query<'sql>,
    catalog: &mut C,
    parallel: bool,
    optimizer: &Optimizer,
) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let mut logical = crate::logical_plan(query)?;
    logical.apply_rule(&optimizer.predicates)?;
    for &rule in &optimizer.plan_rules {
        logical.apply_rule(rule)?;
    }
    Planner { catalog, optimizer }.block(logical, parallel, false)
}

struct Planner<'a, C> {
    catalog: &'a mut C,
    optimizer: &'a Optimizer,
}

impl<C: PlanCatalog> Planner<'_, C> {
    fn block<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        parallel: bool,
        correlated: bool,
    ) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
        let Block {
            source,
            mut spec,
            limit,
        } = Block::split(node)?;
        let input = self.source(source, &mut spec, limit, parallel, correlated)?;
        Ok(OptimizedPlan { spec, input, limit })
    }
}
