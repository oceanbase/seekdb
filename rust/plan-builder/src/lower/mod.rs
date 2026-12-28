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

//! Bind the chosen relational tree against its authorized storage and input layouts.

mod block;
use block::Block;

mod access;
mod catalog;
mod catalog_paths;
pub use catalog_paths::CatalogKey;
mod builder;
mod query;
mod shape;
pub use access::{full_hash_clause, integer_intervals};
pub use builder::PlanBuildError;
pub use catalog::{
    ColumnOrigin, ColumnOrigins, ExtremumPath, JoinMethods,
    JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism, PlanCatalog, ScanTable,
    TargetObserver, TargetOrigin,
};

pub mod membership;
pub mod partition_exists;

type LoweredBlock<'sql, T, I> = (builder::PlannedBlock<'sql, T, I>, ColumnOrigins);

/// Use the same recursive builder for statements and retained CTE definitions.
pub(crate) fn build<'sql, C: PlanCatalog>(
    plan: optimizer::LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
) -> Result<LoweredBlock<'sql, C::Table, C::Index>, C::Error> {
    let (root, discarded) = plan.into_parts();
    for source in discarded {
        catalog.discard(&source)?;
    }
    query::PhysicalPlanBuilder::new(catalog, parallel).build_tree(root)
}

/// EXPLAIN identifies an eliminated input by the gate's Arc. Bind the
/// expression before publishing it to any observer.
fn false_gate() -> physical_expr::ExpressionGroup {
    let gate = physical_expr::PhysicalExpr::constant(
        values::ScalarValue::boolean(false),
        sql_types::Oid::BOOL.sql_type(),
    );
    physical_expr::ExpressionGroup::predicates(vec![gate])
}

/// Apply statement-only decisions after planning the root. Initialization
/// plans must not acquire the main statement's gate or debug worker.
pub(super) fn finish_statement<C: PlanCatalog>(
    plan: &mut physical_plan::PhysicalPlan<C::Table, C::Index>,
    catalog: &mut C,
    options: crate::QueryOptions,
) -> Result<(), C::Error> {
    use physical_plan::{GatherMode, Operator};
    if options.reject {
        let predicates = false_gate();
        let [gate] = predicates.as_slice() else { return Err(optimizer::Unsupported.into()) };
        catalog.observe_rejection(gate, &plan.root);
        plan.root = Operator::Filter {
            input: Box::new(Operator::OneRow),
            predicates,
        };
    }
    if catalog.index_scans_enabled() && catalog.join_methods().nested_loop {
        catalog_paths::restrict(catalog, &mut plan.root)?;
    }
    if options.worker_allowed && catalog.debug_worker(&plan.root) {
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
