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

//! Rewrite operators sharing a lexical scope. A scope owns its join
//! operands, scalar children, WITH definitions and output map.

use crate::logical_plan::{final_outputs, row_limit, needs_row, key_output, SetBranchExecution,
    WorkTable, ScalarProbe, RowProbe, RecursiveAnchor, SubqueryTest, JoinScope};
mod source;
use source::{source, visit_scoped_expressions};
mod cte;
mod grouping;
mod existence;
pub mod fixed_exists;
mod joined_exists;
mod witness;
mod constant_join;
mod collapse;
mod singleton;
mod expand;
use expand::{build_block, simple, simple_exists_projection, simple_subquery};

// A leading LATERAL can require row probes without a preceding row.
// Conversely a non-lateral derived table can inherit outer bindings.
#[derive(Clone, Copy, Default)]
struct InputScope {
    lateral: bool,
    has_parents: bool,
}

impl InputScope {
    fn probe(correlated: bool) -> Self {
        Self { lateral: correlated, has_parents: correlated }
    }
}

impl LogicalPlan<'_> {
    pub(crate) fn expand(&mut self, evaluator: &dyn ExpressionEvaluator) -> Result<(), Unsupported> {
        let LogicalOperator::Scope(_) = &self.root else { return Ok(()) };
        let LogicalOperator::Scope(mut scope) = std::mem::replace(&mut self.root, LogicalOperator::OneRow) else { unreachable!() };
        if !simple(&scope) {
            self.discarded.extend(cte::localize(&mut scope)?);
        }
        self.root = build_block(*scope, InputScope::default(), evaluator)?;
        Ok(())
    }
}

use crate::logical_plan::scope::Operand;
use crate::{ExpressionEvaluator, LogicalOperator, LogicalPlan, Unsupported};
mod associate;
mod full;
use super::fields;
mod keys;
mod merge;
mod simple;
mod subquery;
mod pull_up;
mod prune;
mod self_join;
mod window;

use query::Expr;
use sql_types::Oid;

pub use full::UnsupportedFullJoin;

/// Facts read from the same statement snapshot as binding.
pub trait Catalog: Copy {
    type Error: From<UnsupportedFullJoin> + From<Unsupported>;
    fn count_star_equivalent(self) -> Result<bool, Self::Error>;
    fn repeatable_scan(self, table: Oid, only: bool) -> Result<bool, Self::Error>;
    fn has_row_security(self, table: Oid) -> Result<bool, Self::Error>;
    fn grouping_key(self, table: Oid, only: bool, columns: &[u64]) -> Result<Option<Vec<u64>>, Self::Error>;
    fn strict_join_key(self, table: Oid, only: bool, columns: &[u64]) -> Result<bool, Self::Error>;
    fn self_join_key(
        self,
        table: Oid,
        only: bool,
        columns: &[u64],
        expressions: &[Expr],
    ) -> Result<bool, Self::Error>;
    fn required_attributes(self, table: Oid) -> Result<Vec<u64>, Self::Error>;
    fn estimated_rows(self, table: Oid) -> Result<Option<f32>, Self::Error>;
}

pub fn has_unread_ctes(mut plan: LogicalPlan<'_>) -> bool {
    let LogicalOperator::Scope(scope) = &mut plan.root else { return false };
    cte::prune_scalar_outputs(scope, &mut plan.discarded).is_some()
}

pub(super) fn rewrite_scopes<'sql, C: Catalog>(
    catalog: C,
    evaluator: &dyn ExpressionEvaluator,
    plan: &mut LogicalPlan<'sql>,
    from_limit: usize,
    join_limit: usize,
    write_target: bool,
) -> Result<Option<Box<crate::logical_plan::Initializers<'sql>>>, C::Error> {
    let LogicalOperator::Scope(scope) = &mut plan.root else { return Ok(None) };
    let query = scope.as_mut();
    if simple(query) {
        if !write_target {
            keys::simplify(catalog, query)?;
        }
        return Ok(None);
    }
    visit_scoped_expressions(query, 0, |expr, _| fields::project(expr));
    pull_up::rewrite(query);
    let retained = cte::prune_scalar_outputs(query, &mut plan.discarded);
    collapse::collapse_from(query, from_limit);
    prune::suffix(catalog, evaluator, query, &mut plan.discarded, write_target, true)?;
    if !write_target {
        merge::apply(catalog, query)?;
        keys::simplify(catalog, query)?;
        subquery::coalesce(catalog, query, &mut plan.discarded)?;
        subquery::pull_up(catalog, query)?;
    }
    if query.input.operands.len() <= join_limit {
        associate::left_inputs(query);
    }
    for child in &mut query.apply {
        if child.input.operands.len() <= join_limit && associate::has_outer_gate(child) {
            associate::left_inputs(child);
        }
    }
    associate::post_filter(query);
    full::validate(query)?;
    let Some(indices) = retained else { return Ok(None) };
    let [Operand::Derived { query, .. }] = query.input.operands.as_mut_slice() else {
        return Err(Unsupported.into());
    };
    let names = query.definitions.iter().map(|def| String::from_utf8_lossy(&def.name).into_owned()).collect();
    let definitions = indices.into_iter().rev().map(|i| {
        let definition = query.definitions.remove(i);
        (i, LogicalPlan::scoped(definition.plan))
    }).collect();
    Ok(Some(Box::new(crate::logical_plan::Initializers { names, definitions })))
}
