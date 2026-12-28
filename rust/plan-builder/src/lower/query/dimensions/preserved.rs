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

//! Bind the preserved constant row and restore declaration order.
use super::*;
use optimizer::physical_planner::join::{JoinPlan,JoinStrategy,Singleton};

pub(in super::super) fn build<C: PlanCatalog>(
    node: LogicalOperator<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let LogicalOperator::Join {
        mut left, right, strategy: Some(JoinPlan{method: JoinStrategy::Singleton(choice), ..}), ..
    } = node else { return Err(Unsupported.into()) };
    let Singleton { restriction, filter_prefix, buffer_prefix } = *choice;
    let local = if filter_prefix {
        let LogicalOperator::Join { conditions, .. } = left.as_mut() else { return Err(Unsupported.into()) };
        std::mem::take(conditions)
    } else { Vec::new() };
    let mut filters = vec![restriction];
    let mut columns = vec![];
    let (mut prefix, mut slots, mut origins) = super::super::join_tree(
        *left,
        &[],
        &mut filters,
        catalog,
        parameters,
        super::super::JoinRequest {
            output_columns: Some(&mut columns),
            ..Default::default()
        },
    )?;
    if !filters.is_empty() {
        return Err(Unsupported.into());
    }
    if !local.is_empty() {
        let Node::Join { outer, .. } = &mut prefix else {
            return Err(Unsupported.into());
        };
        let mut bindings =
            PhysicalExprBuilder::join(slots[..slots.len() - 1].iter().map(Vec::as_slice).collect());
        let predicates = local
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<_, _>>()?;
        let input = std::mem::replace(outer, Box::new(Node::OneRow));
        **outer = Node::Filter { input, predicates: physical_expr::ExpressionGroup::predicates(predicates)};
    }
    if buffer_prefix {
        prefix = reverse(prefix, &columns, slots.last().ok_or(Unsupported)?.len());
    }
    let row = input(*right, &[], &[], &[], catalog, parameters)?;
    let mut top = condition(vec![]);
    top.output = JoinOutput::PreserveLeft {
        null_width: columns.len(),
    };
    let items = (row.slots.len()..row.slots.len() + columns.len())
        .chain(0..row.slots.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    let join = Node::Join {
        outer: Box::new(outer_node(row.source)),
        inner: plan(prefix, columns),
        method: JoinMethod::NestedLoop { probe: None },
        condition: top,
    };
    slots.push(row.slots);
    origins.push(row.origin);
    Ok((
        Node::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(items, 0),
        },
        slots,
        origins,
    ))
}

fn reverse<T, I>(root: Node<T, I>, cols: &[sql_types::ColumnDesc], width: usize) -> Node<T, I> {
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        method: JoinMethod::NestedLoop { probe: None },
        mut condition,
    } = root
    else {
        return root;
    };
    if condition.output != JoinOutput::Matches
        || !condition.predicates.is_empty()
        || condition.lateral
        || !condition.on_probes.is_empty()
    {
        return Node::Join {
            outer,
            inner: Inner::Table(right),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        };
    }
    let n = cols.len() - width;
    condition.reuse = InnerReuse::Materialize;
    let input = Node::Join {
        outer: Box::new(outer_node(Inner::Table(right))),
        inner: plan(*outer, cols[..n].to_vec()),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let items = (width..cols.len())
        .chain(0..width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    }
}
