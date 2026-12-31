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

//! Evaluate an immutable expression key once per outer join input row.
//! Keep the WHERE filter above null extension, even when it repeats a key.
use physical_plan::OperatorKind;
use physical_plan::{
    Inner, JoinMethod, JoinOutput, Operator as Node, Projection, ProjectionItem as Item,
};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::{ColumnDesc, RowLayout};
use std::sync::Arc;

fn local(e: &Arc<PhysicalExpr>, offset: usize, width: usize) -> Option<Arc<PhysicalExpr>> {
    let mut found = false;
    let key = super::lateral_join::remap(e, &|i| i.checked_sub(offset).filter(|i| *i < width))?;
    key.visit_inputs(&mut |_| found = true);
    found.then_some(key)
}

fn keys(test: &PhysicalExpr, left: usize, right: usize) -> Option<[Arc<PhysicalExpr>; 2]> {
    let (a, b) = match test.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } if function.comparison() == Some(query::Comparison::Eq) => {
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            (a, b)
        }
        Kind::NativeCompare(query::Comparison::Eq, _, a, b) => (a, b),
        _ => return None,
    };
    if !crate::access::signed_key_pair(a.result_type(), b.result_type()) {
        return None;
    }
    [(a, b), (b, a)]
        .into_iter()
        .find_map(|(l, r)| Some([local(l, 0, left)?, local(r, left, right)?]))
}

fn projection<T, I>(node: &mut Node<T, I>, items: Vec<Item>) {
    *node = Node::draft(OperatorKind::Projection {
        input: Box::new(std::mem::replace(node, Node::draft(OperatorKind::OneRow))),
        expressions: Projection::from_items(items, 0),
    });
}

fn append<T, I>(node: &mut Node<T, I>, width: usize, expr: Arc<PhysicalExpr>) -> InputSlot {
    if let Some(slot) = expr.input_slot() {
        return slot;
    }
    let mut items: Vec<_> = (0..width).map(|i| Item::Forward(InputSlot(i))).collect();
    items.push(Item::Compute {
        result_type: expr.result_type().clone(),
        expr,
    });
    projection(node, items);
    InputSlot(width)
}

// Matching scans of the same table have comparable cardinality. Retain
// only one signed key per input row, independent of heap payload width.
pub(super) fn count_candidate<C: super::PlanCatalog>(
    node: &super::LogicalPlan<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    use super::LogicalPlan;
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Full,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return Ok(false);
    };
    let (
        LogicalPlan::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: b,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    if a.id != b.id
        || a.version != b.version
        || a.only != b.only
        || !on_probes.is_empty()
        || !matches!(conditions.as_slice(), [test] if test.is_immutable())
        || [a, b].iter().any(|t| {
            t.sampling.is_some()
                || t.partitions.is_some()
                || t.snapshot.is_some()
                || t.index_hints.is_some()
        })
    {
        return Ok(false);
    }
    let Some(rows) = catalog.analyzed_rows(a)? else {
        return Ok(false);
    };
    let bytes = catalog.single_key_build_bytes(rows.ceil() as usize);
    Ok(bytes
        <= physical_plan::InnerReuse::buffer_limit(sql_function::DEFAULT_MEMORY_BUDGET_BYTES)
            as f64)
}

// No column above this join is read. HashPairs emits one row per match
// or unmatched input, so duplicate and NULL keys still count separately.
pub(super) fn compact_count<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) {
    use physical_plan::{InnerReuse, PhysicalPlan};
    let [lhs, rhs] = slots else { return };
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        condition,
        method,
    }, .. } = root
    else {
        return;
    };
    if !matches!(method, JoinMethod::NestedLoop { probe: None })
        || !matches!(inner, Inner::Table(_))
        || !matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
        || condition.lateral
        || !condition.on_probes.is_empty()
        || condition.left_nulls != Some(lhs.len())
        || !matches!(condition.output, JoinOutput::PreserveLeft { null_width } if null_width == rhs.len())
        || !matches!(condition.reuse, InnerReuse::Scan | InnerReuse::Materialize)
    {
        return;
    }
    let [test] = condition.predicates.as_slice() else {
        return;
    };
    let Some([x, y]) = keys(test, lhs.len(), rhs.len()) else {
        return;
    };
    if x.input_slot().is_some() && y.input_slot().is_some() {
        return;
    }
    let output = RowLayout::new(vec![ColumnDesc::new(y.result_type().clone(), true)]);
    let source = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output,
        })),
    );
    let Inner::Query(plan) = inner else {
        unreachable!()
    };
    plan.root = super::outer_node(source);
    let key = |expr: Arc<PhysicalExpr>| match expr.input_slot() {
        Some(slot) => Item::Forward(slot),
        None => Item::Compute {
            result_type: expr.result_type().clone(),
            expr,
        },
    };
    projection(outer, vec![key(x)]);
    projection(&mut plan.root, vec![key(y)]);
    condition.predicates = Default::default();
    condition.reuse = InnerReuse::Scan;
    condition.left_nulls = Some(1);
    condition.output = JoinOutput::PreserveLeft { null_width: 1 };
    *method = JoinMethod::HashPairs {
        keys: vec![(InputSlot(0), InputSlot(0))],
        build_left: false,
        widths: (1, 1),
    };
}

pub(super) fn hash<T, I>(root: &mut Node<T, I>, left: usize, right: usize) {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method,
    }, .. } = root
    else {
        return;
    };
    if !matches!(method, JoinMethod::NestedLoop { probe: None })
        || condition.lateral
        || !condition.on_probes.is_empty()
        || condition.left_nulls != Some(left)
        || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==right)
        || inner.output.columns().len() != right
    {
        return;
    }
    let [test] = condition.predicates.as_slice() else {
        return;
    };
    let Some([x, y]) = keys(test, left, right) else {
        return;
    };
    if x.input_slot().is_some() && y.input_slot().is_some() {
        return;
    }
    let lw = left + usize::from(x.input_slot().is_none());
    let rw = right + usize::from(y.input_slot().is_none());
    if rw > right {
        let mut columns = inner.output.columns().to_vec();
        columns.push(ColumnDesc::new(y.result_type().clone(), true));
        inner.output = RowLayout::new(columns);
    }
    let pair = (append(outer, left, x), append(&mut inner.root, right, y));
    // HashPairs rechecks the exact signed integer equality on every hit.
    // No other ON clause can see the temporary columns.
    condition.predicates = Default::default();
    condition.left_nulls = Some(lw);
    condition.output = JoinOutput::PreserveLeft { null_width: rw };
    *method = JoinMethod::HashPairs {
        keys: vec![pair],
        build_left: false,
        widths: (lw, rw),
    };
    let restore = (0..left)
        .chain(lw..lw + right)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect();
    projection(root, restore);
}

// A merge key belongs to the input. A WHERE expression referring to the
// same columns belongs above null extension and must be evaluated again.
pub(super) fn merge_right<T, I>(
    root: &mut Node<T, I>,
    left: usize,
    ids: &[u64],
    columns: &[catalog_types::Column],
) {
    let Node { kind: OperatorKind::Join {
        inner: Inner::Table(_),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = root
    else {
        return;
    };
    let right = ids.len();
    if condition.lateral
        || !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==right)
        || !matches!(
            condition.reuse,
            physical_plan::InnerReuse::Scan | physical_plan::InnerReuse::Materialize
        )
    {
        return;
    }
    let [test] = condition.predicates.as_slice() else {
        return;
    };
    let Some([x, y]) = keys(test, left, right) else {
        return;
    };
    let Some(probe) = x.input_slot() else { return };
    if y.input_slot().is_some() {
        return;
    }
    let Some(mut layout) = ids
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
    layout.push(ColumnDesc::new(y.result_type().clone(), true));
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        mut condition,
        ..
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let mut input = super::outer_node(inner);
    let key = append(&mut input, right, y);
    // The merge executor checks exact signed equality and excludes NULL keys.
    condition.reuse = physical_plan::InnerReuse::Scan;
    condition.predicates = Default::default();
    condition.output = JoinOutput::PreserveLeft {
        null_width: right + 1,
    };
    *root = Node::draft(OperatorKind::Join {
        outer,
        inner: Inner::Query(Box::new(physical_plan::PhysicalPlan {
            root: input,
            output: RowLayout::new(layout),
        })),
        condition,
        method: JoinMethod::Merge {
            keys: vec![(probe, key)],
        },
    });
    projection(
        root,
        (0..left + right)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect(),
    );
}

// A projection over OneRow has no ordering to reuse for a merge.
pub(super) fn singleton<T, I>(mut node: &Node<T, I>) -> bool {
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = node {
        node = input;
    }
    matches!(node, Node { kind: OperatorKind::OneRow, .. })
}

pub(super) fn literal<T, I>(node: &Node<T, I>) -> Option<&values::ScalarValue> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let [Item::Constant(value, _)] = items.as_slice() else {
        return None;
    };
    matches!(**input, Node { kind: OperatorKind::OneRow, .. }).then_some(value)
}

// Fold only the preserved singleton. The other constant is a field of
// the full join result, so its NULL extension must precede this filter.
pub(super) fn restrict_group<T, I>(root: &mut Node<T, I>) {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(group),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = root
    else {
        return;
    };
    let Some(value) = literal(outer) else { return };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(rhs),
        method: JoinMethod::HashPairs {
            widths: (left, 1), ..
        },
        condition: full,
        ..
    }, .. } = &group.root
    else {
        return;
    };
    if full.left_nulls != Some(*left)
        || literal(&rhs.root).is_none()
        || !matches!(full.output, JoinOutput::PreserveLeft { .. })
        || condition.lateral
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !matches!(
            condition.reuse,
            physical_plan::InnerReuse::Scan | physical_plan::InnerReuse::Materialize
        )
    {
        return;
    }
    let [test] = condition.predicates.as_slice() else {
        return;
    };
    let Some(local) = super::lateral_join::projected::replace(
        test,
        InputSlot(0),
        value,
        *left + 1,
        InputSlot(*left),
    ) else {
        return;
    };
    super::wrap_filter(&mut group.root, vec![local]);
    condition.reuse = physical_plan::InnerReuse::Scan;
    condition.predicates = Default::default();
}

/// Qualifiers on the preserved scan of an optional join group can
/// restrict that scan before the group generates any matching rows.
pub(super) fn restrict_preserved<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) {
    let [left, middle, _] = slots else { return };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(group),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = root
    else {
        return;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        condition: nested,
        method: JoinMethod::NestedLoop { probe: None },
        inner: Inner::Table(_),
    }, .. } = &mut group.root
    else {
        return;
    };
    let truth = |p: &Arc<PhysicalExpr>| match p.kind() {
        Kind::Truth(field) => field.input_slot(),
        _ => None,
    };
    if !matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
        || ![&*condition, &*nested].iter().all(|c| {
            matches!(c.output, JoinOutput::PreserveLeft { .. })
                && c.on_probes.is_empty()
                && c.left_nulls.is_none()
                && !c.lateral
                && c.parent_width == 0
        })
        || !matches!(nested.predicates.as_slice(),[test] if truth(test).is_some_and(|slot|slot.0<middle.len()))
        || !condition.predicates.iter().all(|p| {
            truth(p).is_some()
                || matches!(p.kind(),Kind::IsNotNull(v) if v.input_slot().is_some())
        })
    {
        return;
    }
    let Some(predicates) = condition
        .predicates
        .iter()
        .map(|p| local(p, left.len(), middle.len()))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    if !predicates
        .iter()
        .any(|v| truth(v) == truth(&nested.predicates[0]))
    {
        return;
    }
    super::wrap_filter(outer.as_mut(), predicates);
    condition.predicates = Default::default();
    condition.reuse = physical_plan::InnerReuse::Scan;
    nested.reuse = physical_plan::InnerReuse::Scan;
}
