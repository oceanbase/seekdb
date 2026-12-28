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

mod validate;
pub use validate::InvalidPlan;
mod block;
use block::Block;

mod access;
mod catalog;
mod catalog_paths;
mod builder;
mod query;
mod shape;
pub use access::integer_intervals;
pub use builder::PlanBuildError;
pub use catalog::{
    ColumnOrigin, ColumnOrigins, JoinMethods,
    JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism, PlanCatalog, ScanTable,
    TargetObserver, TargetOrigin,
};

mod membership;
mod partition_exists;

type LoweredBlock<'sql, T, I> = (builder::PlannedBlock<'sql, T, I>, ColumnOrigins);

/// Use the same recursive builder for statements and retained CTE definitions.
pub(crate) fn build<'sql, C: PlanCatalog>(
    plan: optimizer::LogicalPlan<'sql,C::Bindings>,
    catalog: &mut C,
    parallel: bool,
) -> Result<LoweredBlock<'sql, C::Table, C::Index>, C::Error> {
    let width=plan.output().map(<[_]>::len);
    let (mut root, discarded,bindings) = plan.into_parts();
    catalog.install_bindings(bindings)?;
    validate::check(&mut root,&discarded,catalog)?;
    for source in discarded {
        catalog.discard(&source)?;
    }
    let built=query::PhysicalPlanBuilder::new(catalog, parallel).build_tree(root)?;
    catalog.finish_bindings()?;
    if let Some(expected)=width {
        let actual=built.0.output_columns.len();
        if actual!=expected {return Err(InvalidPlan::OutputWidth{expected,actual}.into());}
    }
    Ok(built)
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

/// Bind the statement result while preserving the original output layout.
pub(super) fn statement_root<C: PlanCatalog>(
    mut root: physical_plan::Operator<C::Table, C::Index>,
    catalog: &mut C,
    statement: optimizer::physical_planner::Statement,
) -> Result<physical_plan::Operator<C::Table, C::Index>, C::Error> {
    use physical_plan::{GatherMode, Operator};
    if statement == optimizer::physical_planner::Statement::Empty {
        let predicates = false_gate();
        let [gate] = predicates.as_slice() else { return Err(optimizer::Unsupported.into()) };
        catalog.observe_rejection(gate, &root);
        return Ok(Operator::Filter {
            input: Box::new(Operator::OneRow),
            predicates,
        });
    }
    if statement == optimizer::physical_planner::Statement::SingleCopy {
        root = Operator::Gather {
            input: Box::new(root),
            mode: GatherMode::SingleCopy,
            splits: vec![],
            leader_end: None,
            keys: vec![],
        };
    }
    Ok(root)
}
