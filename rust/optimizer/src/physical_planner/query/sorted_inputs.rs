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

//! Use a common leading order of two derived inputs for a merge join.
//! Extra equalities remain join filters, including repeated keys.
use physical_plan::OperatorKind;
use super::{reduce, LogicalPlan, PlanCatalog};
use physical_plan::{
    Inner, JoinMethod, Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey,
};
use query::{Expr, Predicate};
use physical_expr::InputSlot;

/// Projecting either side of a strict inner merge key preserves its
/// order. Verify the logical column identity before it becomes a slot.
pub(super) fn forwards_join_key(node: &LogicalPlan<'_>) -> bool {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return false;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return false;
    };
    let [item] = columns.as_slice() else {
        return false;
    };
    let LogicalPlan::Join {
        kind: query::JoinKind::Inner,
        conditions,
        left,
        right,
        ..
    } = &**input
    else {
        return false;
    };
    let (LogicalPlan::Scan { .. }, LogicalPlan::Scan { .. }, [p]) =
        (&**left, &**right, conditions.as_slice())
    else {
        return false;
    };
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return false;
    };
    super::access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && matches!(item.expression, Expr::Column(_))
        && (left == &item.expression || right == &item.expression)
}

pub(super) fn merge_extension<T, I>(
    right: &Inner<T, I>,
    conditions: &[Predicate],
    width: usize,
    bindings: &mut super::PhysicalExprBuilder<'_>,
) -> Option<JoinMethod> {
    let Inner::Query(plan) = right else {
        return None;
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = &plan.root else {
        return None;
    };
    if !matches!(
        input.as_ref(),
        Node { kind: OperatorKind::Join {
            method: JoinMethod::Merge { .. },
            ..
        }, .. }
    ) || conditions.len() != 1
    {
        return None;
    }
    let (l, r) = reduce::subtree_key(conditions, width, bindings)?;
    (r.0 == 0).then_some(JoinMethod::MergeFromRight { keys: vec![(l, r)] })
}

pub(super) fn order_column(node: &LogicalPlan<'_>) -> Option<Expr> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalPlan::Order { input, keys } = input.as_ref() else {
        return None;
    };
    let [key] = keys.as_slice() else { return None };
    let LogicalPlan::Project { input, columns, .. } = input.as_ref() else {
        return None;
    };
    if !matches!(input.as_ref(), LogicalPlan::Scan { .. }) {
        return None;
    }
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &columns.get(index.0)?.expression,
        other => other,
    };
    matches!(expr, Expr::Column(_)).then(|| expr.clone())
}

fn ascending(key: &SortKey, slot: InputSlot) -> bool {
    !key.descending && !key.nulls_first && key.slot == slot && key.comparison == Default::default()
}

pub(super) fn common<T, I>(
    left: &Node<T, I>,
    right: &Inner<T, I>,
    conditions: &[Predicate],
    width: usize,
    bindings: &mut super::PhysicalExprBuilder<'_>,
) -> Option<JoinMethod> {
    let Node { kind: OperatorKind::Sort { keys: lhs, .. }, .. } = left else {
        return None;
    };
    let Inner::Query(plan) = right else {
        return None;
    };
    let Node { kind: OperatorKind::Sort { keys: rhs, .. }, .. } = &plan.root else {
        return None;
    };
    let mut keys = Vec::new();
    for ((p, l), r) in conditions.iter().zip(lhs).zip(rhs) {
        let Some(JoinMethod::Merge { keys: pair }) =
            reduce::preserving_merge(std::slice::from_ref(p), width, bindings)
        else {
            break;
        };
        let [(a, b)] = pair.as_slice() else { break };
        if !ascending(l, *a) || !ascending(r, *b) {
            break;
        }
        keys.push((*a, *b));
    }
    (!keys.is_empty()).then_some(JoinMethod::Merge { keys })
}

/// Substitute an ordered heap scan only when the one sort key is a
/// forward of the base column and its index includes all required rows.
pub(super) fn order_scan<C: PlanCatalog>(
    catalog: &C,
    inner: &mut Inner<C::Table, C::Index>,
    expr: &Expr,
) -> Result<(), C::Error> {
    use physical_plan::{Projection, ProjectionItem};
    let Inner::Query(plan) = inner else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Sort { keys, input, .. }, .. } = &mut plan.root else {
        return Ok(());
    };
    let [key] = keys.as_slice() else {
        return Ok(());
    };
    if !ascending(key, key.slot) || !expr.sql_type().is_some_and(|t| t.is_signed_integer()) {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input: scan,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    if !matches!(items.get(key.slot.0), Some(ProjectionItem::Forward(_))) {
        return Ok(());
    }
    let Node { kind: OperatorKind::Scan { table, access }, .. } = scan.as_mut() else {
        return Ok(());
    };
    if !matches!(
        access,
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
    ) {
        return Ok(());
    }
    let mut paths = catalog.ordered_leaves(table, expr)?;
    if paths.len() != 1 {
        return Ok(());
    }
    let Some((handle, Some(index))) = paths.pop() else {
        return Ok(());
    };
    *table = handle;
    *access = super::merge_group::scan(super::OrderedIndex {
        storage: index,
        positions: vec![0],
        fetch_heap: true,
    });
    plan.root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
    Ok(())
}

/// When the right relation already supplies the entire merge order, sort
/// just the left side. An equality can reuse a left column with a different
/// direction later: the earlier term already decides all non-peer rows.
pub(super) fn ordered_full<T, I>(
    left: &mut Node<T, I>,
    right: &Inner<T, I>,
    columns: &[sql_types::ColumnDesc],
    method: &mut JoinMethod,
    tests: usize,
) {
    let JoinMethod::Merge { keys } = method else {
        return;
    };
    let Inner::Query(plan) = right else { return };
    let Node { kind: OperatorKind::Sort { keys: order, .. }, .. } = &plan.root else {
        return;
    };
    if keys.len() != tests || keys.len() > order.len() || columns.is_empty() {
        return;
    }
    let mut sort = Vec::<SortKey>::new();
    let mut descending = Vec::new();
    for (&(l, r), &key) in keys.iter().zip(order) {
        if key.slot != r
            || key.comparison != Default::default()
            || !columns
                .get(l.0)
                .is_some_and(|c| c.sql_type.is_signed_integer())
        {
            return;
        }
        if !sort.iter().any(|s| s.slot == l) {
            sort.push(SortKey { slot: l, ..key });
        }
        descending.push(key.descending);
    }
    *left = Node::draft(OperatorKind::Sort {
        input: Box::new(std::mem::replace(left, Node::draft(OperatorKind::OneRow))),
        input_layout: sql_types::RowLayout::new(columns.to_vec()).into(),
        keys: sort,
        presorted: 0,
        window_order: true,
    });
    *method = JoinMethod::OrderedFull {
        keys: std::mem::take(keys),
        descending,
    };
}
