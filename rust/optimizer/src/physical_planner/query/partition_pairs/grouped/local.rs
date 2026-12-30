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

//! Distribute grouping over aligned joins. A key from the nullable
//! side can acquire NULL in every leaf and needs a final combine step.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::AggregateExpr as Agg;
use sql_types::Oid;

fn sort<T, I>(node: Node<T, I>, layout: &Arc<RowLayout>, key: SortKey) -> Node<T, I> {
    Node::draft(OperatorKind::Sort {
        input: Box::new(node),
        input_layout: layout.clone(),
        keys: vec![key],
        presorted: 0,
        window_order: false,
    })
}

/// Only a single equijoin of physical leaf scans proves that the hash
/// key also routes the pair. Composite paths may route on another key.
fn disjoint<T, I>(node: &Node<T, I>, slot: InputSlot) -> Option<bool> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method: JoinMethod::HashPairs { keys, widths, .. },
    }, .. } = node
    else {
        return None;
    };
    let [(x, y)] = keys.as_slice() else {
        return None;
    };
    shape::full_scan(outer)?;
    shape::full_scan(&inner.root)?;
    Some(
        (slot == *x && condition.left_nulls.is_none())
            || (slot.0 == widths.0 + y.0 && condition.output == JoinOutput::Matches),
    )
}

fn calls(
    exprs: &[Agg],
    layout: &RowLayout,
    partial: bool,
) -> Option<(Vec<Agg>, Vec<Agg>, Arc<RowLayout>, usize)> {
    let mut local = vec![];
    let mut final_calls = vec![];
    let mut columns = vec![];
    let mut key = None;
    for (i, expr) in exprs.iter().enumerate() {
        match expr {
            Agg::GroupKey(slot) if key.is_none() => {
                key = Some(i);
                columns.push(layout.column(slot.0)?.clone());
                local.push(Agg::GroupKey(*slot));
                final_calls.push(Agg::GroupKey(InputSlot(i)));
            }
            Agg::Call(call) if partial => {
                let (worker, leader) = call.parallel_calls(InputSlot(i))?;
                columns.push(ColumnDesc::new(Oid::BYTEA.sql_type(), true));
                local.push(Agg::Call(worker));
                final_calls.push(Agg::Call(leader));
            }
            Agg::Call(call) => local.push(Agg::Call(call.clone())),
            _ => return None,
        }
    }
    Some((local, final_calls, RowLayout::new(columns).into(), key?))
}

pub(in super::super::super) fn apply<T, I>(root: &mut Node<T, I>, hash: bool) {
    let Node { kind: OperatorKind::Sort { input, keys, .. }, .. } = root else {
        return;
    };
    let mut child = input.as_mut();
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(_),
    }, .. }
    | Node { kind: OperatorKind::Filter { input, .. }, .. } = child
    {
        child = input.as_mut()
    }
    let Some(final_key) = distribute(child, hash) else {
        return;
    };
    if matches!(keys.as_slice(),[k] if k.slot==final_key.slot && k.comparison==final_key.comparison &&
        k.descending==final_key.descending && k.nulls_first==final_key.nulls_first)
    {
        *root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
    }
}

// Return the ordering delivered by a final grouped pass. A complete
// per-leaf hash aggregate has no global ordering.
fn distribute<T, I>(node: &mut Node<T, I>, hash: bool) -> Option<SortKey> {
    let Node { kind: OperatorKind::Aggregate {
        input,
        input_layout,
        keys,
        sets,
        expressions,
        hashed,
    }, .. } = node
    else {
        return None;
    };
    let [key] = keys.as_slice() else { return None };
    let key = *key;
    if !sets.is_empty()
        || expressions.len() < 2
        || key.comparison != Default::default()
        || !physical_plan::hashable_group_column(&input_layout.column(key.slot.0)?.sql_type)
    {
        return None;
    }
    let local_input = match input.as_mut() {
        Node { kind: OperatorKind::Sort { input, keys, .. }, .. } if keys.len() == 1 => input.as_mut(),
        n => n,
    };
    let Node { kind: OperatorKind::Projection {
        input: source,
        expressions: projection,
    }, .. } = local_input
    else {
        return None;
    };
    let items = shape::unmemoized_items(projection)?;
    let ProjectionItem::Forward(slot) = items.get(key.slot.0)? else {
        return None;
    };
    if matches!(source.as_ref(),Node { kind: OperatorKind::Join{outer,inner:Inner::Query(inner),..}, .. }
        if matches!(**outer,Node { kind: OperatorKind::Append{..}, .. }) && matches!(inner.root,Node { kind: OperatorKind::Append{..}, .. }))
    {
        // Whole rows must be formed at the parent descriptor.
        if hash
            && !*hashed
            && expressions
                .iter()
                .all(|e| matches!(e, Agg::Call(_) | Agg::GroupKey(_)))
        {
            if let Node { kind: OperatorKind::Sort { input: sorted, .. }, .. } = input.as_mut() {
                **input = std::mem::replace(sorted.as_mut(), Node::draft(OperatorKind::OneRow));
                *hashed = true;
            }
        }
        return None;
    }
    if !items
        .iter()
        .all(|i| matches!(i, ProjectionItem::Forward(_)))
    {
        return None;
    }
    let Node { kind: OperatorKind::Append { children }, .. } = source.as_mut() else {
        return None;
    };
    if children.len() < 2 {
        return None;
    }
    let mut partial = false;
    for join in children.iter() {
        partial |= !disjoint(join, *slot)?
    }
    // All branches have the same input layout. Derive the transition
    // and final expressions once, before moving any child out of the plan.
    let (local, combine, layout, group) = calls(expressions, input_layout, partial)?;
    let mut branches = Vec::with_capacity(children.len());
    for join in std::mem::take(children) {
        let projected = Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: projection.clone(),
        });
        let source = if hash {
            projected
        } else {
            sort(projected, input_layout, key)
        };
        branches.push(Node::draft(OperatorKind::Aggregate {
            input: Box::new(source),
            input_layout: input_layout.clone(),
            keys: vec![key],
            sets: vec![],
            expressions: local.clone(),
            hashed: hash,
        }));
    }
    if !partial {
        *node = Node::draft(OperatorKind::Append { children: branches });
        return None;
    }
    let final_key = SortKey {
        slot: InputSlot(group),
        ..key
    };
    let source = if hash {
        sort(Node::draft(OperatorKind::Append { children: branches }), &layout, final_key)
    } else {
        merge(branches, final_key, &layout)
    };
    *node = Node::draft(OperatorKind::Aggregate {
        input: Box::new(source),
        input_layout: layout,
        keys: vec![final_key],
        sets: vec![],
        expressions: combine,
        hashed: false,
    });
    Some(final_key)
}

/// Compare the two hash orientations. For duplicate keys a smaller table
/// can still be a poor build side if probes visit many rows per bucket.
pub(in super::super) fn build_left<C: PlanCatalog>(
    catalog: &C,
    tables: [&C::Table; 2],
    keys: [u64; 2],
    [n, m]: [f32; 2],
) -> Result<bool, C::Error> {
    let left = catalog.leaf_frequencies(tables[0], keys[0])?;
    let right = catalog.leaf_frequencies(tables[1], keys[1])?;
    if left.is_empty() || right.is_empty() {
        return Ok(n < m);
    }
    let overlap: f32 = left
        .iter()
        .map(|(k, f)| {
            right
                .iter()
                .find(|(v, _)| v == k)
                .map_or(0., |(_, p)| p * f)
        })
        .sum();
    let work = 2. + (n + m) * 0.0125 + 0.01 * (n * m * overlap).max(1.);
    let cost = |build: f32, probe: f32, values: &[(i64, f32)]| {
        let bucket = values
            .iter()
            .map(|(_, p)| build * p)
            .fold(1., f32::max)
            .round();
        work + 0.01 * build + 0.0025 * probe * bucket * 0.5
    };
    let l = cost(n, m, &left);
    let r = cost(m, n, &right);
    Ok(if (l - r).abs() <= l.min(r) * 0.01 {
        n < m
    } else {
        l < r
    })
}
