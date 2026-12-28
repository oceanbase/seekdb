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

//! A positive row equality ANY cannot be true on a null-extended row
//! when at least one component is a plain Var from the nullable input.
//! If both the test and the correlation depend only on that input, evaluate
//! the subplan there and use an inner join for the surviving tuples.
use super::*;
use optimizer::SubqueryTest;
use optimizer::physical_planner::subquery::Required;
use physical_plan::{InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalPlan};
use query::Predicate;

pub(super) fn build<'s, C: PlanCatalog>(
    choice: Required,
    outer: LogicalOperator<'s>,
    inner: LogicalOperator<'s>,
    predicates: &[Predicate],
    test: &SubqueryTest,
    spec: ProjectionSpec<'s>,
    limit: optimizer::RowLimit,
    catalog: &mut C,
) -> Result<PlannedQuery<'s, C::Table, C::Index>, C::Error> {
    let LogicalOperator::Join { left, right, .. } = outer else {
        return Err(Unsupported.into());
    };
    let mut params = Default::default();
    let mut a = input(*left, &[], &[], &[], catalog, &mut params)?;
    let b = input(*right, &[], &[], &[], catalog, &mut params)?;
    let sub = input(inner, &[], &[], &[], catalog, &mut params)?;
    let slot = |slots: &[u64], id| {
        slots
            .iter()
            .position(|k| *k == id)
            .map(InputSlot)
            .ok_or(Unsupported)
    };
    let keys = (
        slot(&a.slots, choice.key[0])?,
        slot(&b.slots, choice.key[1])?,
    );
    if let Some(index)=choice.index {
        reduce::bind_key(catalog, &mut a.source, &a.slots, &a.columns, index)?;
    }
    let mut cols = vec![];
    b.append_columns(&mut cols)?;
    // Retain the range numbers of the original query without adding
    // any slots for the relation outside the subplan's scope.
    let mut bindings = PhysicalExprBuilder::join(vec![&[], &b.slots]);
    let (predicates, test) =
        crate::lower::builder::subquery(&mut bindings, &sub.slots, predicates, test)?;
    params.extend(bindings.parameter_types());
    let filtered = Operator::SubqueryFilter {
        outer: Box::new(outer_node(b.source)),
        inner: sub.source,
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
        test,
    };
    let root = Operator::Join {
        outer: Box::new(outer_node(a.source)),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: filtered,
            output: sql_types::RowLayout::new(cols),
        })),
        method: JoinMethod::HashPairs {
            keys: vec![keys],
            build_left: true,
            widths: (a.slots.len(), b.slots.len()),
        },
        condition: JoinCondition {
            predicates: Default::default(),
            output: JoinOutput::Matches,
            reuse: InnerReuse::Scan,
            lateral: false,
            on_probes: vec![],
            left_nulls: None,
            parent_width: 0,
        },
    };
    let mut plan = builder::project_query(
        spec,
        PhysicalExprBuilder::join(vec![&a.slots, &b.slots]),
        root,
        limit,
    )?;
    plan.parameter_types.extend(params);
    Ok((plan, ColumnOrigins::Relations(vec![a.origin, b.origin])))
}
