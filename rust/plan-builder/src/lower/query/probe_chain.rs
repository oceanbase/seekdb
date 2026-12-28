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

use super::{PlanCatalog, access, lateral_join};
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{Predicate, RelationIndex};
use sql_types::RowLayout;

use optimizer::physical_planner::join::sequence::{Key, Tail};

fn forward<T, I>(node: Node<T, I>, start: usize, n: usize) -> Node<T, I> {
    Node::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(
            (start..start + n)
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    }
}

fn scan<T, I>(table: T, index: I, slot: InputSlot) -> Node<T, I> {
    Node::Scan {
        table,
        access: ScanAccess::Secondary {
            index,
            key: IndexSearch::Outer {
                slot,
                position: 0,
                covered: false,
            },
        },
    }
}

fn eligible<T, I>(c: &JoinCondition<T, I>) -> bool {
    !c.lateral
        && c.on_probes.is_empty()
        && c.left_nulls.is_none()
        && c.parent_width == 0
        && matches!(c.output, JoinOutput::PreserveLeft { .. })
        && c.reuse == InnerReuse::Scan
}

fn single<T, I>(
    node: &mut Node<T, I>,
    slots: &[Vec<u64>],
    prefix: usize,
    on: &[Predicate],
    columns: &[catalog_types::Column],
) {
    let Node::IndexNestedLoopJoin(j) = node else {
        return;
    };
    if on.is_empty()
        || j.suffix.is_some()
        || !eligible(&j.condition)
        || on.len() != j.condition.predicates.len()
    {
        return;
    }
    let Some((driver, id)) = access::join_equality(&on[0], RelationIndex(prefix)) else {
        return;
    };
    if driver.relation.0 + 1 != prefix
        || !driver.column_type.sql_type.is_signed_integer()
        || !slots[prefix].contains(&id)
    {
        return;
    }
    let start = slots[..prefix - 1].iter().map(Vec::len).sum::<usize>();
    let width = start + slots[prefix - 1].len();
    if !(start..width).contains(&j.outer_slot.0) {
        return;
    }
    let mut local = vec![];
    let mut other = vec![];
    for e in &j.condition.predicates[1..] {
        let mut near = true;
        let mut uses_inner = false;
        e.visit_inputs(&mut |slot| {
            near &= slot.0 >= start;
            uses_inner |= slot.0 >= width
        });
        if near && uses_inner {
            local.push(e.clone())
        } else {
            other.push(e.clone())
        }
    }
    if local.is_empty() {
        return;
    }
    let Some(layout) = slots[prefix]
        .iter()
        .map(|id| {
            columns
                .iter()
                .find(|c| c.id == *id)
                .map(|c| c.column_type.clone())
        })
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let Node::IndexNestedLoopJoin(j) = std::mem::replace(node, Node::OneRow) else {
        unreachable!()
    };
    let input = scan(j.inner.table, j.inner.index, j.outer_slot);
    let filter = Node::Filter {
        input: Box::new(Node::BindOuter {
            input: Box::new(input),
        }),
        predicates: physical_expr::ExpressionGroup::predicates(local),
    };
    let mut condition = j.condition;
    condition.predicates = physical_expr::ExpressionGroup::predicates(other);
    condition.lateral = true;
    *node = Node::Join {
        outer: j.outer,
        condition,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: forward(filter, width, layout.len()),
            output: RowLayout::new(layout),
        })),
        method: JoinMethod::NestedLoop { probe: None },
    };
}

fn binding(key: Key, slots: &[Vec<u64>]) -> Option<InputSlot> {
    let leading = slots
        .get(..key.relation)?
        .iter()
        .map(Vec::len)
        .sum::<usize>();
    Some(InputSlot(
        leading
            + slots
                .get(key.relation)?
                .iter()
                .position(|&id| id == key.column)?,
    ))
}
pub(super) fn bind<C: PlanCatalog>(
    tail: Tail,
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    prefix: usize,
    on: &[Predicate],
    columns: &[catalog_types::Column],
) -> Result<(), C::Error> {
    if matches!(tail, Tail::Single) && slots.len() == prefix + 1 {
        single(node, slots, prefix, on, columns);
        return Ok(());
    }
    let Node::Join {
        inner: Inner::Query(pair),
        condition,
        method,
        ..
    } = node
    else {
        return Ok(());
    };
    if slots.len() != prefix + 2 || !eligible(condition) || condition.predicates.len() != on.len() {
        return Ok(());
    }
    let Node::Join {
        outer,
        inner: Inner::Table(b),
        condition: local,
        ..
    } = &pair.root
    else {
        return Ok(());
    };
    let Node::Scan {
        table: a,
        access: ScanAccess::Table(_),
    } = outer.as_ref()
    else {
        return Ok(());
    };
    if local.left_nulls.is_some()
        || pair.output.columns().len() != slots[prefix].len() + slots[prefix + 1].len()
        || local.reuse == InnerReuse::Empty
        || local.lateral
        || !local.on_probes.is_empty()
        || !matches!(local.output, JoinOutput::Matches)
    {
        return Ok(());
    }
    let Tail::Pair([x, y]) = tail else {
        return Ok(());
    };
    let i = x.predicate;
    let j = y.predicate;
    let u = binding(x, slots).ok_or(optimizer::Unsupported)?;
    let v = binding(y, slots).ok_or(optimizer::Unsupported)?;
    let first = catalog.bind_index(a, x.index)?;
    let second = catalog.bind_index(b, y.index)?;
    let width = slots[..prefix].iter().map(Vec::len).sum::<usize>();
    let Some(mut tests) = local
        .predicates
        .iter()
        .map(|e| lateral_join::remap(e, &|n| n.checked_add(width)))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    tests.extend(
        condition
            .predicates
            .iter()
            .enumerate()
            .filter(|(k, _)| *k != i && *k != j)
            .map(|(_, p)| p.clone()),
    );
    let Node::Join {
        outer,
        inner: Inner::Table(b),
        condition: mut local,
        ..
    } = std::mem::replace(&mut pair.root, Node::OneRow)
    else {
        unreachable!()
    };
    let Node::Scan { table: a, .. } = *outer else {
        unreachable!()
    };
    let n = slots[prefix].len();
    let layout = RowLayout::new(pair.output.columns()[n..].to_vec());
    local.predicates = physical_expr::ExpressionGroup::predicates(tests);
    local.reuse = InnerReuse::Scan;
    let branch = Node::Join {
        outer: Box::new(Node::BindOuter {
            input: Box::new(scan(a, first, u)),
        }),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: scan(b, second, v),
            output: layout,
        })),
        condition: local,
        method: JoinMethod::NestedLoop { probe: None },
    };
    pair.root = forward(branch, width, pair.output.columns().len());
    condition.predicates = Default::default();
    condition.lateral = true;
    *method = JoinMethod::NestedLoop { probe: None };
    Ok(())
}
