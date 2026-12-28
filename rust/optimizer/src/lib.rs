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

//! Construct, rewrite and cost logical plans over bound SQL expressions.

pub mod logical_optimizer;
pub mod logical_plan;
mod path;
pub mod physical_planner;

pub use logical_optimizer::{Optimizer, scopes::fixed_exists};
pub use logical_plan::{
    key_output,
    LogicalPlan, ScanBinding, SourceIdentity, JoinScope, LogicalOperator, RecursiveAnchor, RowLimit,
    RowProbe, ScalarProbe, SetBranchExecution, SubqueryTest, Unsupported, WorkTable,
};
pub use physical_planner::{scan::access, Statistics};

/// The consumer determines which statement-level transformations are legal.
/// Initialization plans inherit neither a write guard nor a statement gate.
#[derive(Clone, Copy)]
pub enum Purpose<'a> {
    Read { parameters: Option<logical_optimizer::Parameters<'a>>, allow_worker: bool },
    WriteSource { guard: bool, partition_delete: bool },
    Init,
}

/// Apply logical rules without binding physical input slots.
pub fn optimize<'sql, C: Statistics>(
    mut plan: LogicalPlan<'sql>,
    catalog: &mut C,
    optimizer: &Optimizer,
    purpose: Purpose<'_>,
) -> Result<LogicalPlan<'sql>, C::Error> {
    optimizer.rewrite(&mut plan, catalog, purpose)?;
    if let Some(retained) = &mut plan.retained {
        for (_, init) in &mut retained.definitions {
            optimizer.rewrite(init, catalog, Purpose::Init)?;
            select(init, catalog, Purpose::Init)?;
        }
    }
    select(&mut plan, catalog, purpose)?;
    Ok(plan)
}

fn select<C: Statistics>(
    plan: &mut LogicalPlan<'_>,
    catalog: &mut C,
    purpose: Purpose<'_>,
) -> Result<(), C::Error> {
    plan.root.walk(logical_optimizer::Traversal::BottomUp, &mut |node| {
        physical_planner::set::select(catalog, node)?;
        physical_planner::join::reorder(catalog, node)
    })?;
    let sample = matches!(purpose, Purpose::Read { parameters: Some(_), .. });
    let partition_delete = matches!(purpose, Purpose::WriteSource { partition_delete: true, .. });
    let allow_worker = plan.retained.is_none() && matches!(purpose, Purpose::Read { allow_worker: true, .. });
    let (cost, statement) = physical_planner::search::select(catalog, &mut plan.root, sample, partition_delete, plan.empty, allow_worker)?;
    plan.scan_cost = cost.or(plan.scan_cost);
    plan.statement = statement;
    Ok(())
}
