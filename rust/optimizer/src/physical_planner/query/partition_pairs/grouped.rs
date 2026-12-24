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

//! Partial grouping above aligned FULL USING joins. NULL extension
//! makes the grouping expressions distinct from either input's keys.
use super::*;
use physical_plan::{
    AggregateExpr, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    SortKey,
};
use physical_expr::PhysicalExprKind;
use std::sync::Arc;

pub(in super::super) mod reduced;
pub(in super::super) mod local;

fn scan<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = node
    else {
        return None;
    };
    Some(table)
}

fn sorted<T, I>(table: T, layout: &Arc<RowLayout>, keys: Vec<SortKey>) -> Node<T, I> {
    Node::Sort {
        input: Box::new(outer_node(Inner::Table(table))),
        input_layout: layout.clone(),
        keys,
        presorted: 0,
        window_order: false,
    }
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    if columns.len() != l.len() + r.len() {
        return Ok(());
    }
    let Node::Aggregate {
        hashed: false,
        input,
        input_layout,
        keys,
        sets,
        expressions,
    } = &*root
    else {
        return Ok(());
    };
    if !sets.is_empty()
        || keys.is_empty()
        || expressions.len() != keys.len()
        || !keys.iter().enumerate().all(|(i, k)| {
            k.slot.0 == i
                && !k.descending
                && !k.nulls_first
                && matches!(k.comparison, sql_types::query::SortComparison::Default)
                && matches!(expressions[i],AggregateExpr::GroupKey(slot) if slot==k.slot)
        })
    {
        return Ok(());
    }
    let Node::Sort {
        input,
        keys: sort,
        presorted: 0,
        ..
    } = input.as_ref()
    else {
        return Ok(());
    };
    if sort.len() != keys.len()
        || !sort.iter().zip(keys).all(|(a, b)| {
            a.slot == b.slot && !a.descending && !a.nulls_first && a.comparison == b.comparison
        })
    {
        return Ok(());
    }
    let Node::Projection {
        input,
        expressions: projection,
    } = input.as_ref()
    else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = projection
    else {
        return Ok(());
    };
    let (input, filters) = match input.as_ref() {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        method: JoinMethod::Merge { keys: pairs },
        condition,
    } = input
    else {
        return Ok(());
    };
    if !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==r.len())
        || condition.left_nulls != Some(l.len())
        || !condition.on_probes.is_empty()
        || condition.lateral
        || condition.parent_width != 0
        || items.len() != pairs.len()
        || items.len() != keys.len()
        || pairs.len() != condition.predicates.len()
    {
        return Ok(());
    }
    let Some(left) = scan(outer) else {
        return Ok(());
    };
    let mut leaves = Vec::new();
    for (item, (a, b)) in items.iter().zip(pairs) {
        let ProjectionItem::Compute { expr, .. } = item else {
            return Ok(());
        };
        let PhysicalExprKind::FirstNonNull { inputs, .. } = expr.kind() else {
            return Ok(());
        };
        let [x, y] = &inputs[..] else {
            return Ok(());
        };
        if !x.result_type().is_signed_integer()
            || x.result_type() != y.result_type()
            || x.input_slot() != Some(*a)
            || y.input_slot() != Some(InputSlot(l.len() + b.0))
        {
            return Ok(());
        }
        if leaves.is_empty() {
            leaves =
                catalog.aligned_partitions([left, right], [l[a.0], r[b.0]], i64::MIN..=i64::MAX)?;
        }
    }
    if leaves.len() < 2 {
        return Ok(());
    }
    let left_layout = Arc::new(RowLayout::new(columns[..l.len()].to_vec()));
    let right_layout = Arc::new(RowLayout::new(columns[l.len()..].to_vec()));
    let mut children = Vec::new();
    for [(left, _), (right, _)] in leaves {
        let order = |left: bool| {
            pairs
                .iter()
                .zip(keys)
                .map(|((a, b), k)| SortKey {
                    slot: if left { *a } else { *b },
                    ..*k
                })
                .collect()
        };
        let mut node = Node::Join {
            outer: Box::new(sorted(left, &left_layout, order(true))),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: sorted(right, &right_layout, order(false)),
                output: (*right_layout).clone(),
            })),
            method: JoinMethod::Merge {
                keys: pairs.clone(),
            },
            condition: JoinCondition {
                output: condition.output,
                left_nulls: condition.left_nulls,
                on_probes: vec![],
                reuse: InnerReuse::Scan,
                lateral: false,
                parent_width: 0,
                predicates: condition.predicates.clone(),
            },
        };
        if !filters.is_empty() {
            node = Node::Filter {
                input: Box::new(node),
                predicates: physical_expr::ExpressionGroup::predicates(filters.to_vec()),
            }
        }
        let projection = Node::Projection {
            input: Box::new(node),
            expressions: projection.clone(),
        };
        let sorted = Node::Sort {
            input: Box::new(projection),
            input_layout: input_layout.clone(),
            keys: sort.clone(),
            presorted: 0,
            window_order: false,
        };
        children.push(Node::Aggregate {
            hashed: false,
            input: Box::new(sorted),
            input_layout: input_layout.clone(),
            keys: keys.clone(),
            sets: vec![],
            expressions: keys
                .iter()
                .map(|k| AggregateExpr::GroupKey(k.slot))
                .collect(),
        });
    }
    let merged = super::super::ordered_union::merge_keys(children, keys, input_layout);
    let Node::Aggregate { input, .. } = root else {
        unreachable!()
    };
    **input = merged;
    Ok(())
}
