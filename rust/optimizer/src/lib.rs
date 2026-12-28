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

//! Query normalization, logical rules and physical planning for bound SQL.

pub mod logical_optimizer;
pub mod logical_plan;
mod path;
pub mod physical_planner;
pub mod plan;
pub mod query_optimizer;

pub use logical_optimizer::Optimizer;
pub use logical_plan::{
    collapse_from, constant_join, fixed_exists, grouped_scan, joined_exists, key_output,
    LogicalPlan, prune_scalar_outputs, witness, JoinScope, LogicalOperator, RecursiveAnchor, RowLimit,
    RowProbe, ScalarProbe, SubqueryTest, Unsupported, WorkTable,
};
pub use physical_planner::{scan::access, PlanCatalog, Statistics};
pub use plan::OptimizedPlan;

/// Apply logical rules without binding physical input slots.
pub fn optimize<'sql, C: Statistics>(
    mut plan: LogicalPlan<'sql>,
    catalog: &C,
    optimizer: &Optimizer,
) -> Result<LogicalPlan<'sql>, C::Error> {
    optimizer.rewrite(&mut plan, catalog)?;
    if catalog.join_search().is_some() {
        plan.root.walk(logical_optimizer::Traversal::BottomUp, &mut |node| {
            physical_planner::join::reorder(catalog, node)
        })?;
    }
    Ok(plan)
}
