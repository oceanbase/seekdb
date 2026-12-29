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
mod logical_plan;
pub mod physical_planner;
pub mod plan;
pub mod query_optimizer;

pub use logical_optimizer::Optimizer;
pub use logical_plan::{
    collapse_from, constant_join, fixed_exists, grouped_scan, joined_exists, key_output,
    logical_plan, prune_scalar_outputs, witness, JoinScope, LogicalPlan, RecursiveAnchor, RowLimit,
    RowProbe, ScalarProbe, SubqueryTest, Unsupported, WorkTable,
};
pub use physical_planner::{scan::access, PlanCatalog};
pub use plan::OptimizedPlan;
use query::Query;

/// Build an executable operator tree using the authorized catalog bindings.
pub fn optimize<'sql, C: PlanCatalog>(
    mut query: Query<'sql>,
    catalog: &mut C,
    parallel: bool,
    optimizer: &Optimizer,
) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let unused = logical_plan::cte::localize(&mut query)?;
    let mut logical = logical_plan::root(query, |inputs| {
        physical_planner::prefer_membership_chain(catalog, inputs)
    })?;
    optimizer.rewrite(&mut logical)?;
    for source in unused {
        catalog.discard(&source)?;
    }
    physical_planner::plan(logical, catalog, parallel)
}
