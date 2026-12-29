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

//! When a parent consumes only the cardinality of an inner join, repeated
//! build keys need a count rather than a copy of each matching heap row.
use super::{OrderedIndex, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    Inner, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan, Projection, ProjectionItem,
};
use sql_types::RowLayout;

pub(super) fn compact<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    spec: &mut ProjectionSpec<'_>,
    choice: optimizer::physical_planner::join::projection::group::Multiplicity,
) -> Result<(), C::Error> {
    let [lhs, rhs] = slots else { return Ok(()) };
    let Node::Join {
        outer,
        inner,
        method,
        condition,
    } = root
    else {
        return Ok(());
    };
    if condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || condition.lateral
        || !condition.on_probes.is_empty()
        || !condition.predicates.is_empty()
    {
        return Ok(());
    }
    let JoinMethod::Hash {
        outer: keys,
        inner: build,
    } = method
    else {
        return Ok(());
    };
    let [probe] = keys.as_slice() else {
        return Ok(());
    };
    let Node::Scan {
        table,
        access: path,
    } = outer.as_mut()
    else {
        return Ok(());
    };
    if !matches!(inner, Inner::Table(_)) {
        return Ok(());
    }
    let [left, right] = choice.keys;
    if lhs.get(probe.0) != Some(&left) || rhs.get(build.0) != Some(&right) {
        return Ok(());
    }
    let index = choice.equality;
    if index >= spec.filter.len() {
        return Err(Unsupported.into());
    }
    let mut column = choice.column;
    if let Some(index) = choice.index {
        *path = super::merge_group::scan(OrderedIndex {
            storage: catalog.bind_index(table, index)?,
            positions: vec![0],
            fetch_heap: false,
        });
    }
    let mut bindings = PhysicalExprBuilder::join(vec![&[], rhs]);
    spec.filter.remove(index);
    let predicates = spec
        .filter
        .drain(..)
        .map(|p| bindings.predicate(&p))
        .collect::<Result<Vec<_>, _>>()?;
    column.nullable = true;
    let output = RowLayout::new(vec![column]);
    let old = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Node::OneRow,
            output,
        })),
    );
    let mut child = super::outer_node(old);
    if !predicates.is_empty() {
        child = Node::Filter {
            input: Box::new(child),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        };
    }
    let Inner::Query(plan) = inner else {
        return Err(Unsupported.into());
    };
    plan.root = Node::Projection {
        input: Box::new(child),
        expressions: Projection::from_items(vec![ProjectionItem::Forward(*build)], 0),
    };
    *method = JoinMethod::CountedHash { probe: *probe };
    Ok(())
}
