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

//! A stable, row-independent restriction on a joined write guards the
//! command once, even when the source scan never produces a tuple.
use crate::{LogicalOperator, LogicalPlan};
use query::Expr;
use sql_types::postgres::routines::Volatility;

fn requires_input(value: &Expr) -> bool {
    matches!(
        value,
        Expr::Subquery { .. } | Expr::OutputRef { .. } | Expr::Column(_)
    ) || value.any_child(requires_input)
}

pub(super) fn extract(plan: &mut LogicalPlan<'_>) {
    use LogicalOperator::*;
    let mut node = &mut plan.root;
    // Only the source block's WHERE governs the command. Never pull a test
    // from a derived row, a join condition, HAVING or a scalar subquery.
    while let Page { input, .. }
    | Limit { input, .. }
    | Order { input, .. }
    | Distinct { input, .. }
    | Project { input, .. }
    | Aggregate { input, .. }
    | Window { input, .. }
    | ScalarApply { outer: input, .. } = node
    {
        node = input;
    }
    let Filter { input, predicates } = node else {
        return;
    };
    predicates.retain(|test| {
        let expression = Expr::Predicate(Box::new(test.clone()));
        if requires_input(&expression)
            || expression.references_outer()
            || expression.uses_parameter()
            || expression.exceeds_volatility(Volatility::Stable)
        {
            return true;
        }
        plan.startup.push(expression);
        false
    });
    if predicates.is_empty() {
        *node = std::mem::replace(input.as_mut(), OneRow);
    }
}
