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
pub mod scopes;
mod constant;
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
pub use constant::{constant_integer, constant_value};
mod conditions;
pub use conditions::{contradiction, order_scan_filters};
mod predicate;
mod push_down;
mod rules;
mod tree;

pub use predicate::{Phase, Pipeline, PredicateRule};
pub use push_down::PredicatePushDown;
pub use rules::{FoldIntegerKeys, PruneRanges};
pub use tree::{PlanRule, Traversal};

use crate::{LogicalOperator, Unsupported};

/// Register once and reuse the rules across statements. Each pass runs
/// on the entire owned tree, including plans referenced by scalar probes.
pub struct Optimizer {
    pub predicates: Pipeline,
    pub plan_rules: Vec<&'static dyn PlanRule>,
}

impl Optimizer {
    pub fn new(fold: &'static FoldIntegerKeys) -> Self {
        Self {
            predicates: Pipeline::new(vec![fold]),
            plan_rules: vec![&PredicatePushDown, &PruneRanges],
        }
    }

    /// Joined updates and deletes depend on the original target row
    /// identity. Leave their predicate placement to the write planner.
    pub fn for_write(fold: &'static FoldIntegerKeys) -> Self {
        Self {
            predicates: Pipeline::new(vec![fold]),
            plan_rules: vec![&PruneRanges],
        }
    }

    pub fn rewrite<C: crate::Statistics>(
        &self,
        plan: &mut crate::LogicalPlan<'_>,
        catalog: &C,
        purpose: crate::Purpose<'_>,
    ) -> Result<(), C::Error> {
        // The entire scope graph is covered before CTE extraction.
        if !matches!(purpose,crate::Purpose::Init){presence::guard(plan,catalog)?;}
        if let (LogicalOperator::Scope(scope),Some(action))=(&mut plan.root,plan.action) {
            plan.action_filter=write_source::rewrite(scope,action);
        }
        if !matches!(purpose, crate::Purpose::Init) {
            view::push_filters(&mut plan.root,catalog)?;
            let (from_limit, join_limit) = catalog.collapse_limits();
            plan.retained = scopes::rewrite_scopes(
                catalog.scope_catalog(), plan, from_limit, join_limit,
                matches!(purpose, crate::Purpose::WriteSource { .. }),
            )?;
        }
        plan.expand()?;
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
            plan.empty = empty::proven(&plan.root);
        }
        plan.root.walk(Traversal::TopDown, &mut |node| {
            outer_join::reduce(node);
            remove_redundant_null_test(node, catalog)?;
            scalar_source::fold(node);
            values_array::simplify(node);
            fields::project_inputs(node);
            // A parent restriction may fix a DISTINCT ON key in its child.
            set_inputs::push_filters(node);
            derived::push_filters(node);
            distinct::simplify(node);
            Ok::<_, C::Error>(())
        })?;
        eliminate::left_join(plan, catalog)?;
        let mut count_star = None;
        plan.root.walk(Traversal::BottomUp, &mut |node| {
            set_inputs::prune(node);
            distinct::fold_limit(node);
            aggregate::prune_source(node, &mut plan.discarded);
            distinct::consumer_order(node);
            scalar_projection::pull_up(node);
            aggregate::simplify_count(catalog, node, &mut count_star)
        })?;
        plan.root.apply_rule(&self.predicates)?;
        for &rule in &self.plan_rules {
            plan.root.apply_rule(rule)?;
        }
        Ok(())
    }
}

impl PlanRule for Pipeline {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        if let LogicalOperator::Filter { predicates, .. } = node {
            self.run(predicates);
        }
        Ok(())
    }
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
