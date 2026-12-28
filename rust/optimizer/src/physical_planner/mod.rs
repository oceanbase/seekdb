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
mod statistics;
pub use statistics::Statistics;
pub mod scan;

mod access;
mod catalog;
mod catalog_paths;
pub use catalog_paths::CatalogKey;
mod builder;
mod query;
mod shape;
pub use access::{full_hash_clause, integer_intervals};
pub use builder::{target_column, PhysicalExprBuilder, PlanBuildError};
pub use query::{contradiction, order_scan_filters};
pub use catalog::{
    ColumnOrigin, ColumnOrigins, ExtremumPath, JoinMethods,
    JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism, PlanCatalog, ScanTable,
    TargetObserver, TargetOrigin,
};

/// Choose physical operators and build the executable tree. Scalar binding
/// uses the chosen input layout, including its hidden keys and probe slots.
pub fn plan<'sql, C: PlanCatalog>(
    logical: crate::LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
) -> Result<crate::plan::OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    for source in logical.discarded {
        catalog.discard(&source)?;
    }
    let (selected, origins) = query::PhysicalPlanBuilder::new(catalog, parallel).build_tree(logical.root)?;
    Ok(crate::plan::OptimizedPlan {
        root: selected.plan.root,
        output: selected.plan.output,
        parameters: selected.parameter_types,
        targets: selected.output_columns,
        origins,
    })
}

/// Compile a bound schema expression against the actual physical column order.
pub fn build_row_expression(
    expr: &::query::Expr,
    columns: &[u64],
) -> Result<std::sync::Arc<physical_expr::PhysicalExpr>, PlanBuildError> {
    builder::PhysicalExprBuilder::standalone(columns).expression(expr)
}

/// EXPLAIN identifies an eliminated input by the gate's Arc. Bind the
/// expression before publishing it to any observer.
pub(crate) fn false_gate() -> physical_expr::ExpressionGroup {
    let gate = physical_expr::PhysicalExpr::constant(
        values::ScalarValue::boolean(false),
        sql_types::Oid::BOOL.sql_type(),
    );
    physical_expr::ExpressionGroup::predicates(vec![gate])
}

/// Apply statement-only decisions after planning the root. Initialization
/// plans must not acquire the main statement's gate or debug worker.
pub fn finish_statement<C: PlanCatalog>(
    plan: &mut crate::OptimizedPlan<'_, C::Table, C::Index>,
    catalog: &mut C,
    reject: Option<physical_expr::ExpressionGroup>,
    worker_allowed: bool,
) -> Result<(), C::Error> {
    use physical_plan::{GatherMode, Operator};
    if let Some(predicates) = reject {
        let [gate] = predicates.as_slice() else { return Err(crate::Unsupported.into()) };
        catalog.observe_empty_join(gate, &plan.root, None);
        plan.root = Operator::Filter {
            input: Box::new(Operator::OneRow),
            predicates,
        };
    }
    if catalog.index_scans_enabled() && catalog.join_methods().nested_loop {
        catalog_paths::restrict(catalog, &mut plan.root)?;
    }
    if worker_allowed && catalog.debug_worker(&plan.root) {
        let child = std::mem::replace(&mut plan.root, Operator::OneRow);
        plan.root = Operator::Gather {
            input: Box::new(child),
            mode: GatherMode::SingleCopy,
            splits: vec![],
            leader_end: None,
            keys: vec![],
        };
    }
    Ok(())
}
