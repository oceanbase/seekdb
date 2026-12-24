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

//! Apply fixed correlation keys at their own scans. A materialized semi
//! join stops at the first witness, including when duplicates are present.
use super::*;
use physical_plan::{InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalPlan};
use crate::fixed_exists::Restrictions;
use query::Predicate;

pub(super) fn choose(
    outer: &LogicalPlan<'_>,
    inner: &LogicalPlan<'_>,
    predicates: &[Predicate],
) -> Option<Restrictions> {
    let scan = |n: &LogicalPlan<'_>, pos: usize| matches!(n,LogicalPlan::Scan{table,lock:None,relation} if relation.0==pos && table.sampling.is_none() && table.index_hints.is_none());
    if !scan(inner, 0) {
        return None;
    }
    let width = match outer {
        n if scan(n, 0) => 1,
        LogicalPlan::Join {
            left,
            right,
            kind: query::JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
        } if scan(left, 0) && scan(right, 1) && conditions.is_empty() && on_probes.is_empty() => 2,
        _ => return None,
    };
    crate::fixed_exists::restrictions(predicates, width)
}

fn join<T, I>(
    outer: PhysicalNode<T, I>,
    inner: PhysicalPlan<T, I>,
    output: JoinOutput,
) -> PhysicalNode<T, I> {
    PhysicalNode::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            predicates: Default::default(),
            output,
            reuse: InnerReuse::Materialize,
            lateral: false,
            on_probes: vec![],
            left_nulls: None,
            parent_width: 0,
        },
    }
}

pub(super) fn build<'s, C: PlanCatalog>(
    outer: LogicalPlan<'s>,
    inner: LogicalPlan<'s>,
    keys: Restrictions,
    spec: ProjectionSpec<'s>,
    limit: crate::RowLimit,
    catalog: &mut C,
) -> Result<PlannedQuery<'s, C::Table, C::Index>, C::Error> {
    let mut params = Default::default();
    let mut scan = |node: LogicalPlan<'s>, tests: &[Predicate]| -> Result<_, C::Error> {
        let table = input(node, tests, &[], &[], catalog, &mut params)?;
        let mut columns = vec![];
        table.append_columns(&mut columns)?;
        let mut bindings = PhysicalExprBuilder::join(vec![&table.slots]);
        let predicates = tests
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<_, _>>()?;
        let plan = PhysicalPlan {
            root: PhysicalNode::Filter {
                input: Box::new(outer_node(table.source)),
                predicates: scalar::ExpressionGroup::predicates(predicates),
            },
            output: sql_types::RowLayout::new(columns),
        };
        Ok((plan, table.slots, table.origin))
    };
    let (first, second) = match outer {
        LogicalPlan::Join { left, right, .. } => (*left, Some(*right)),
        input => (input, None),
    };
    let (first, columns, origin) = scan(first, &keys.outer[0])?;
    let mut slots = vec![columns];
    let mut origins = vec![origin];
    let mut outer = first.root;
    if let Some(second) = second {
        let (right, columns, origin) = scan(second, &keys.outer[1])?;
        slots.push(columns);
        origins.push(origin);
        outer = join(outer, right, JoinOutput::Matches);
    }
    let (inner, _, _) = scan(inner, &keys.inner)?;
    let root = join(outer, inner, JoinOutput::Semi);
    let bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
    let mut plan = builder::project_query(spec, bindings, root, limit)?;
    plan.parameter_types.extend(params);
    Ok((plan, ColumnOrigins::Relations(origins)))
}
