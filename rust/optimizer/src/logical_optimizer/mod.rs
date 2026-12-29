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

//! Structural and predicate rewrites over bound plans.

mod aggregate;
mod block;
pub(crate) use block::hidden_targets;
pub mod scopes;
mod derived;
mod distinct;
mod eliminate;
mod empty;
mod fields;
mod inline;
pub use inline::FunctionSource;
mod scalar_projection;
mod outer_join;
mod write_source;
pub use write_source::push_view_filter;
mod presence;
mod scalar_source;
mod set_inputs;
mod startup;
mod values_array;
mod view;
pub use view::inexpensive_filter;
pub use values_array::Parameters;
mod conditions;
pub use conditions::{contradiction, order_scan_filters};
mod bounds;
mod conjunction;
mod disjunction;
mod having;
mod order;
mod outer;
mod predicate;
mod push_down;
mod rules;
mod tree;

pub(crate) use predicate::{fixed_column, join_key};
pub use conjunction::SimplifyConjunctions;
pub use disjunction::FactorDisjunctions;
pub use order::SimplifyOrder;
pub use outer::ReduceOuterJoins;
pub use predicate::{Phase, Pipeline, PredicateRule};
pub use push_down::PredicatePushDown;
pub use rules::PruneRanges;
pub use tree::{PlanRule, Traversal};
pub(crate) use tree::{walk_probes, InputBinding};

use crate::{LogicalOperator, Unsupported};

/// Register once and reuse the rules across statements. Each pass runs
/// on the entire owned tree, including plans referenced by scalar probes.
pub struct Optimizer {
    pub predicates: Pipeline,
    pub plan_rules: Vec<&'static dyn PlanRule>,
}

impl Optimizer {
    pub fn for_read() -> Self {
        Self {
            predicates: Pipeline::new(vec![&rules::FoldIntegerKeys]),
            plan_rules: vec![
                &FactorDisjunctions,
                &ReduceOuterJoins,
                &PredicatePushDown,
                &SimplifyConjunctions,
                &PruneRanges,
                &SimplifyOrder,
            ],
        }
    }

    /// Joined updates and deletes depend on the original target row
    /// identity. Leave their predicate placement to the write planner.
    pub fn for_write() -> Self {
        Self {
            predicates: Pipeline::new(vec![&rules::FoldIntegerKeys]),
            plan_rules: vec![&PruneRanges],
        }
    }

    pub fn rewrite<C: crate::Statistics>(
        &self,
        plan: &mut crate::LogicalPlan<'_>,
        catalog: &C,
        purpose: crate::Purpose<'_>,
    ) -> Result<(), C::Error> {
        let evaluator = catalog.evaluator();
        // The entire scope graph is covered before CTE extraction.
        if !matches!(purpose,crate::Purpose::Init){presence::guard(plan,catalog)?;}
        if let (LogicalOperator::Scope(scope), Some(action)) = (&mut plan.root, plan.action) {
            plan.action_filter = write_source::rewrite(scope, action, evaluator);
        }
        if !matches!(purpose, crate::Purpose::Init) {
            view::push_filters(&mut plan.root,catalog)?;
            let (from_limit, join_limit) = catalog.collapse_limits();
            plan.retained = scopes::rewrite_scopes(
                catalog.scope_catalog(), evaluator, plan, from_limit, join_limit,
                matches!(purpose, crate::Purpose::WriteSource { .. }),
            )?;
        }
        plan.expand(evaluator)?;
        if matches!(purpose, crate::Purpose::Read { .. }) {
            inline::expand(&mut plan.root, catalog);
        }
        if let crate::Purpose::Read { parameters: Some(parameters), .. } = purpose {
            plan.scan_cost = values_array::specialize(&mut plan.root, catalog, parameters)?;
        }
        if matches!(purpose, crate::Purpose::WriteSource { guard: true }) {
            startup::extract(plan);
        }
        if !matches!(purpose, crate::Purpose::Init) {
            plan.empty = empty::proven(&mut plan.root, catalog.scope_catalog())?;
        }
        simplify_inputs(
            &mut plan.root,
            catalog,
            block::Block { root: true, read: !matches!(purpose, crate::Purpose::WriteSource { .. }), order: &[] },
            &mut plan.discarded,
        )?;
        let mut count_star = None;
        plan.root.walk(Traversal::BottomUp, &mut |node| {
            set_inputs::prune(node, evaluator);
            distinct::fold_limit(node);
            aggregate::prune_source(node, &mut plan.discarded);
            distinct::consumer_order(node);
            scalar_projection::pull_up(node);
            aggregate::simplify_count(catalog, node, &mut count_star)
        })?;
        plan.root.walk(Traversal::BottomUp, &mut |node| {
            if let LogicalOperator::Filter { predicates, .. } = node {
                self.predicates.run(predicates, evaluator);
            }
            Ok::<_, Unsupported>(())
        })?;
        for &rule in &self.plan_rules {
            plan.root.apply_rule(rule)?;
        }
        Ok(())
    }
}

fn simplify_inputs<'sql, C: crate::Statistics>(
    node: &mut LogicalOperator<'sql>,
    catalog: &C,
    block: block::Block<'_>,
    discarded: &mut Vec<crate::ScanBinding<'sql>>,
) -> Result<(), C::Error> {
    let evaluator = catalog.evaluator();
    outer_join::reduce(node);
    remove_redundant_null_test(node, catalog)?;
    scalar_source::fold(node, block, evaluator);
    values_array::simplify(node, catalog)?;
    fields::project_inputs(node);
    // A parent restriction may fix a DISTINCT ON key in its child.
    set_inputs::push_filters(node, evaluator);
    derived::push_filters(node);
    derived::prune_partitions(node);
    distinct::simplify(node);

    block.visit_inputs(node, |input, child| simplify_inputs(input, catalog, child, discarded))?;
    if block.read {
        having::push_down(node, block);
    }
    if block.root {
        eliminate::left_join(node, block, discarded, catalog)?;
    }
    Ok(())
}

// A local NOT NULL check can be redundant even if the quantified value
// belongs to the parent. Only use the inner table's read constraints.
fn remove_redundant_null_test<C: crate::Statistics>(
    node: &mut LogicalOperator<'_>, catalog: &C,
) -> Result<(), C::Error> {
    use query::{Expr, ColumnRef, Predicate};
    let LogicalOperator::SubqueryFilter { inner, test, predicates, .. } = node else { return Ok(()) };
    if !matches!(test.as_ref(), crate::SubqueryTest::Quantified {right:Expr::OuterColumn {..},..}) {
        return Ok(());
    }
    let LogicalOperator::Scan { table, .. } = inner.as_ref() else { return Ok(()) };
    let columns = catalog.scan_metadata(table)?.columns;
    predicates.retain(|predicate| {
        let Predicate::NullTest { row_width: None, operand: Expr::Column(ColumnRef::Column(var)), negated: true } = predicate
            else { return true };
        var.relation.0 != 0 || !columns.iter().any(|c| {
            c.not_null_for_read && var.catalog_id().is_some_and(|id| id.0 == c.id)
        })
    });
    Ok(())
}
