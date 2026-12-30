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

//! Narrow a LEFT JOIN chain with a range scan and use its surviving
//! prefix to parameterize the last scan or an entire inner join group.
use physical_plan::OperatorKind;
use super::{access, lateral_join, LogicalPlan, PlanCatalog};
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::InputSlot;
use sql_types::RowLayout;

pub(super) fn candidate(
    head: &LogicalPlan<'_>,
    tail: &LogicalPlan<'_>,
    filter: &[Predicate],
    on: &[Predicate],
) -> bool {
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        right: Expr::SignedInteger { .. },
        operator,
        ..
    }] = filter
    else {
        return false;
    };
    if v.relation.0 != 0
        || !v.column_type.sql_type.is_signed_integer()
        || !matches!(
            access::key_comparison(*operator),
            Some(
                query::Comparison::Lt
                    | query::Comparison::Le
                    | query::Comparison::Gt
                    | query::Comparison::Ge
            )
        )
    {
        return false;
    }
    if super::shape::logical_scan(head).is_none() || on.len() < 2 || !on.iter().all(Predicate::is_immutable) {
        return false;
    }
    match tail {
        LogicalPlan::Join {
            kind: JoinKind::Inner,
            left,
            right,
            lock: None,
            on_probes,
            conditions,
        } => {
            super::shape::logical_scan(left).is_some()
                && super::shape::logical_scan(right).is_some()
                && on_probes.is_empty()
                && conditions.iter().all(Predicate::is_immutable)
        }
        n => super::shape::logical_scan(n).is_some(),
    }
}

fn forward<T, I>(node: Node<T, I>, start: usize, n: usize) -> Node<T, I> {
    Node::draft(OperatorKind::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(
            (start..start + n)
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    })
}

fn scan<T, I>(table: T, index: I, slot: InputSlot) -> Node<T, I> {
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary {
            index,
            key: IndexSearch::Outer {
                slot,
                position: 0,
                covered: false,
            },
        },
    })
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
    let Node { kind: OperatorKind::IndexNestedLoopJoin(j), .. } = node else {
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
    let Node { kind: OperatorKind::IndexNestedLoopJoin(j), .. } = std::mem::replace(node, Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    let input = scan(j.inner.table, j.inner.index, j.outer_slot);
    let filter = Node::draft(OperatorKind::Filter {
        input: Box::new(Node::draft(OperatorKind::BindOuter {
            input: Box::new(input),
        })),
        predicates: physical_expr::ExpressionGroup::predicates(local),
    });
    let mut condition = j.condition;
    condition.predicates = physical_expr::ExpressionGroup::predicates(other);
    condition.lateral = true;
    *node = Node::draft(OperatorKind::Join {
        outer: j.outer,
        condition,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: forward(filter, width, layout.len()),
            output: RowLayout::new(layout),
        })),
        method: JoinMethod::NestedLoop { probe: None },
    });
}

fn binding(
    on: &[Predicate],
    slots: &[Vec<u64>],
    prefix: usize,
    side: usize,
) -> Option<(usize, u64, InputSlot)> {
    on.iter().enumerate().find_map(|(i, p)| {
        let (v, id) = access::join_equality(p, RelationIndex(side))?;
        let r = v.relation.0;
        if r >= prefix || !v.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let key = v.catalog_id()?.0;
        let slot = slots[..r].iter().map(Vec::len).sum::<usize>()
            + slots[r].iter().position(|k| *k == key)?;
        Some((i, id, InputSlot(slot)))
    })
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    prefix: usize,
    on: &[Predicate],
    columns: &[catalog_types::Column],
) -> Result<(), C::Error> {
    if slots.len() == prefix + 1 {
        single(node, slots, prefix, on, columns);
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(pair),
        condition,
        method,
        ..
    }, .. } = node
    else {
        return Ok(());
    };
    if slots.len() != prefix + 2 || !eligible(condition) || condition.predicates.len() != on.len() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(b),
        condition: local,
        ..
    }, .. } = &pair.root
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan {
        table: a,
        access: ScanAccess::Table(_),
    }, .. } = outer.as_ref()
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
    let Some((i, x, u)) = binding(on, slots, prefix, prefix) else {
        return Ok(());
    };
    let Some((j, y, v)) = binding(on, slots, prefix, prefix + 1) else {
        return Ok(());
    };
    let Some(first) = catalog
        .covering_index(a, &[x], &[x])?
        .filter(|p| p.positions == [0])
    else {
        return Ok(());
    };
    let Some(second) = catalog
        .covering_index(b, &[y], &[y])?
        .filter(|p| p.positions == [0])
    else {
        return Ok(());
    };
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
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(b),
        condition: mut local,
        ..
    }, .. } = std::mem::replace(&mut pair.root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { table: a, .. }, .. } = *outer else {
        unreachable!()
    };
    let n = slots[prefix].len();
    let layout = RowLayout::new(pair.output.columns()[n..].to_vec());
    local.predicates = physical_expr::ExpressionGroup::predicates(tests);
    local.reuse = InnerReuse::Scan;
    let branch = Node::draft(OperatorKind::Join {
        outer: Box::new(Node::draft(OperatorKind::BindOuter {
            input: Box::new(scan(a, first.storage, u)),
        })),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: scan(b, second.storage, v),
            output: layout,
        })),
        condition: local,
        method: JoinMethod::NestedLoop { probe: None },
    });
    pair.root = forward(branch, width, pair.output.columns().len());
    condition.predicates = Default::default();
    condition.lateral = true;
    *method = JoinMethod::NestedLoop { probe: None };
    Ok(())
}
