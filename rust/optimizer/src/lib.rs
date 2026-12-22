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

//! Build a logical tree, apply logical rules, then select physical paths.
//! SQL supplies bound metadata. Codegen consumes the selected plan.

pub mod access;
pub mod catalog;
mod config;
pub mod logical_optimizer;
mod logical_plan;
mod physical_planner;
pub mod plan;

pub use catalog::{PlanCatalog, ScanTable};
pub use config::Optimizer;
pub use logical_optimizer as prep;
pub use logical_plan::{
    key_output, logical_plan, LogicalPlan, RowLimit, ScalarProbe, SubqueryTest, Unsupported,
};
pub use physical_planner::{cost, join};

/// Public path types and index rules shared with SQL and codegen.
pub mod path {
    pub use crate::cost::ProbeKind;
    pub use crate::physical_planner::scan::{equality, range, IndexRule};
    pub use crate::plan::AccessStrategy;
}

pub fn optimize<'sql, C: PlanCatalog>(
    query: query::Query<'sql>,
    catalog: &mut C,
    parallel: bool,
    optimizer: &Optimizer,
) -> Result<plan::OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let mut logical = logical_plan(query)?;
    logical_optimizer::rewrite(&mut logical, &optimizer.predicates, &optimizer.plan_rules)?;
    physical_planner::plan(logical, catalog, parallel, optimizer)
}
