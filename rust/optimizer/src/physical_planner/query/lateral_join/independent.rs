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

//! A lateral subquery may become independent after removing unused
//! target expressions. Join its local partitions first and retain the
//! parent's text equality and post-join filter at the outer level.
use super::super::{outer_node, LogicalPlan, PlanCatalog};
use super::*;
use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};

pub(in super::super) fn widths<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalPlan<'_>,
) -> Option<(usize, usize)> {
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Left,
        ..
    } = node
    else {
        return None;
    };
    if !matches!(left.as_ref(), LogicalPlan::Scan { lock: None, .. }) {
        return None;
    }
    qualify::partition_widths(right, catalog)
}

pub(super) fn text_slot(e: &PhysicalExpr) -> Option<InputSlot> {
    let ty = e.result_type();
    if !matches!(
        ty.builtin(),
        Some(sql_types::Oid::TEXT | sql_types::Oid::VARCHAR)
    ) || ty.text_collation() != Some(charset::TextCollation::C)
    {
        return None;
    }
    match e.kind() {
        Kind::BinaryCast { input } => input.input_slot(),
        _ => e.input_slot(),
    }
}

fn table<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = node
    else {
        return None;
    };
    Some(table)
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    widths: (usize, usize),
) -> Result<(), C::Error> {
    let [driver, _] = slots else { return Ok(()) };
    let width = driver.len();
    let node = match root {
        Node::Sort { input, .. } => input.as_mut(),
        n => n,
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items: targets, .. },
    } = node
    else {
        return Ok(());
    };
    let (node, filters) = match input.as_mut() {
        Node::Filter { input, predicates } => (input.as_mut(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = node
    else {
        return Ok(());
    };
    if !condition.lateral
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.left_nulls.is_some()
        || condition.parent_width != 0
        || !condition.on_probes.is_empty()
    {
        return Ok(());
    }
    let [test] = condition.predicates.as_slice() else {
        return Ok(());
    };
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return Ok(());
    };
    if function.comparison() != Some(query::Comparison::Eq) || !function.is_strict() {
        return Ok(());
    }
    let [l, r] = arguments.as_ref() else {
        return Ok(());
    };
    let (Some(l), Some(r)) = (text_slot(l), text_slot(r)) else {
        return Ok(());
    };
    let (l, r) = if l.0 < width { (l, r) } else { (r, l) };
    if l.0 >= width || r.0 < width {
        return Ok(());
    }
    let Some(base) = table(outer) else {
        return Ok(());
    };
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &q.root
    else {
        return Ok(());
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        method,
        condition: local,
    } = input.as_ref()
    else {
        return Ok(());
    };
    if local.output != JoinOutput::Matches
        || local.lateral
        || local.left_nulls.is_some()
        || local.predicates.len() != 1
        || !local.on_probes.is_empty()
    {
        return Ok(());
    }
    let Some(left) = table(outer) else {
        return Ok(());
    };
    let (a, b) = match method {
        JoinMethod::Hash { outer, inner } if outer.len() == 1 => (outer[0], *inner),
        JoinMethod::HashPairs { keys, .. } if keys.len() == 1 => keys[0],
        _ => return Ok(()),
    };
    let Some(local_test) = remap(&local.predicates[0], &|s| s.checked_sub(local.parent_width))
    else {
        return Ok(());
    };
    let mut end = r.0 + 1;
    let mut use_slot = |slot: InputSlot| end = end.max(slot.0 + 1);
    for p in filters {
        p.visit_inputs(&mut use_slot)
    }
    for target in targets {
        match target {
            Item::Forward(i) => use_slot(*i),
            Item::Compute { expr, .. } => expr.visit_inputs(&mut use_slot),
            _ => {}
        }
    }
    let keep = end - width;
    let Some(needed) = items.get(..keep) else {
        return Ok(());
    };
    let mut local_items = Vec::new();
    for item in needed {
        let Item::Forward(i) = item else {
            return Ok(());
        };
        let Some(slot) = i.0.checked_sub(width) else {
            return Ok(());
        };
        local_items.push(Item::Forward(InputSlot(slot)));
    }
    let (Some(x), Some(y)) = (
        catalog.stored_column(left, a.0)?,
        catalog.stored_column(right, b.0)?,
    ) else {
        return Ok(());
    };
    let pairs = catalog.aligned_partitions([left, right], [x, y], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let drivers = catalog.probe_partitions(base, left)?;
    if drivers.is_empty() {
        return Ok(());
    }
    let children = pairs
        .into_iter()
        .map(|[(left, n), (right, m)]| Node::Join {
            outer: Box::new(outer_node(Inner::Table(left))),
            inner: Inner::Table(right),
            method: JoinMethod::HashPairs {
                keys: vec![(a, b)],
                widths,
                build_left: n < m,
            },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: false,
                parent_width: 0,
                predicates: physical_plan::ExpressionGroup::predicates(vec![local_test.clone()]),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        })
        .collect();
    let local = Node::Projection {
        input: Box::new(Node::Append { children }),
        expressions: Projection::from_items(local_items, 0),
    };
    let output = RowLayout::new(q.output.columns()[..keep].to_vec());
    let driver = Node::Append {
        children: drivers
            .into_iter()
            .map(|(t, _, _)| outer_node(Inner::Table(t)))
            .collect(),
    };
    *node = Node::Join {
        outer: Box::new(driver),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: local,
            output,
        })),
        method: JoinMethod::HashPairs {
            keys: vec![(l, InputSlot(r.0 - width))],
            widths: (width, keep),
            build_left: false,
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            lateral: false,
            parent_width: 0,
            predicates: condition.predicates.clone(),
            output: JoinOutput::PreserveLeft { null_width: keep },
            left_nulls: None,
        },
    };
    Ok(())
}
