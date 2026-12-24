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

mod block;
pub use block::Block;

pub mod cost;
pub mod join;
pub mod scan;

mod access;
mod catalog;
mod catalog_paths;
pub use catalog_paths::CatalogKey;
mod lower;
mod query;
pub use access::{full_hash_clause, integer_intervals};
pub(crate) use lower::prepare_subject_comparison;
pub use lower::{target_column, Lowering, LoweringError};
pub use query::{contradiction, order_scan_filters};
pub use catalog::{
    ColumnOrigin, ColumnOrigins, ExtremumPath, JoinMethods,
    JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism, PlanCatalog, ScanTable,
    TargetObserver, TargetOrigin,
};

/// Choose the physical operators before code generation. Scalar binding here
/// uses the chosen input layout, including its hidden keys and probe slots.
pub fn plan<'sql, C: PlanCatalog>(
    logical: crate::LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
) -> Result<crate::plan::OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let (selected, origins) = query::plan_tree(logical, catalog, parallel)?;
    Ok(crate::plan::OptimizedPlan {
        root: selected.plan.root,
        output: selected.plan.output,
        parameters: selected.parameter_types,
        targets: selected.output_columns,
        origins,
    })
}

/// Compile a bound schema expression against the actual physical column order.
pub fn row_expression(
    expr: &::query::Expr,
    columns: &[u64],
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::standalone(columns).expression(expr)
}

/// Apply statement-only decisions after planning the root. Initialization
/// plans must not acquire the main statement's gate or debug worker.
pub fn finish_statement<C: PlanCatalog>(
    plan: &mut crate::OptimizedPlan<'_, C::Table, C::Index>,
    catalog: &mut C,
    reject: Option<std::sync::Arc<scalar::PhysicalExpr>>,
    worker_allowed: bool,
) -> Result<(), C::Error> {
    use physical_plan::{GatherMode, PhysicalNode};
    if let Some(gate) = reject {
        catalog.observe_empty_join(&gate, &plan.root, None);
        plan.root = PhysicalNode::Filter {
            input: Box::new(PhysicalNode::OneRow),
            predicates: vec![gate],
        };
    }
    if catalog.index_scans_enabled() && catalog.join_methods().nested_loop {
        catalog_paths::restrict(catalog, &mut plan.root)?;
    }
    if worker_allowed && catalog.debug_worker(&plan.root) {
        let child = std::mem::replace(&mut plan.root, PhysicalNode::OneRow);
        plan.root = PhysicalNode::Gather {
            input: Box::new(child),
            mode: GatherMode::SingleCopy,
            splits: vec![],
            leader_end: None,
            keys: vec![],
        };
    }
    Ok(())
}
