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

//! Sort a computed lateral key once per driver row. An inner equality
//! that rejects the nullable side makes it safe to merge inside the
//! parameterized subtree, before reattaching the driver.
use physical_plan::OperatorKind;
use super::super::{merge_group, PlanCatalog, ProjectionSpec};
use super::*;
use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
use sql_types::ColumnDesc;

pub(in super::super) fn eligible(spec: &ProjectionSpec<'_>) -> bool {
    spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.order.is_empty()
        && !spec.distinct
        && spec.projection.iter().all(|t| match &t.expression {
            query::Expr::Column(_) => true,
            query::Expr::Aggregate(a) => {
                a.arguments.is_empty() && a.filter.is_none() && a.order.is_empty() && !a.distinct
            }
            _ => false,
        })
}

fn key<T, I>(
    c: &JoinCondition<T, I>,
    start: usize,
    end: usize,
    items: &[Item],
) -> Option<(Arc<PhysicalExpr>, InputSlot)> {
    if c.output != JoinOutput::Matches
        || c.lateral
        || c.parent_width != 0
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
    {
        return None;
    }
    let [test] = c.predicates.as_slice() else {
        return None;
    };
    let (query::Comparison::Eq, a, b) = product::operands(test)? else {
        return None;
    };
    let (expression, column) = if b.input_slot().is_some() {
        (a, b)
    } else {
        (b, a)
    };
    let right = column.input_slot()?.0.checked_sub(end)?;
    if expression.result_type() != column.result_type()
        || !dependent::strict(expression, start..end)
    {
        return None;
    }
    let expr = remap(
        expression,
        &|slot| match items.get(slot.checked_sub(start)?)? {
            Item::Forward(i) => Some(i.0),
            _ => None,
        },
    )?;
    Some((expr, InputSlot(right)))
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    mut columns: Vec<ColumnDesc>,
    spec: &ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let [driver, derived, right] = slots else {
        return Ok(());
    };
    let start = driver.len();
    let n = derived.len();
    let end = start + n;
    if columns.len() != end + right.len() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = root
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition: optional,
        ..
    }, .. } = outer.as_mut()
    else {
        return Ok(());
    };
    if !optional.lateral
        || !matches!(optional.output, JoinOutput::PreserveLeft { .. })
        || optional.left_nulls.is_some()
        || optional.parent_width != 0
        || !optional.on_probes.is_empty()
        || !qualify::unconditional(optional)
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                layout: workspace,
            },
    }, .. } = &mut plan.root
    else {
        return Ok(());
    };
    if items.len() != n || !items.iter().all(|v| matches!(v, Item::Forward(_))) {
        return Ok(());
    }
    let Some((expr, rhs)) = key(condition, start, end, items) else {
        return Ok(());
    };
    let Some(&id) = right.get(rhs.0) else {
        return Ok(());
    };
    let index = if catalog.index_scans_enabled()
        && spec
            .projection
            .iter()
            .all(|t| matches!(t.expression, query::Expr::Aggregate(_)))
    {
        catalog
            .covering_index(table, &[id], &[id])?
            .filter(|p| !p.fetch_heap && p.positions == [0])
    } else {
        None
    };

    // A cross product below BindOuter has no driver-dependent table scan.
    if let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() {
        if let Node { kind: OperatorKind::Join {
            inner: Inner::Table(_),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
            ..
        }, .. } = input.as_mut()
        {
            if !condition.lateral
                && condition.predicates.is_empty()
                && condition.output == JoinOutput::Matches
            {
                condition.reuse = InnerReuse::Materialize;
            }
        }
    }
    let result_type = expr.result_type().clone();
    items.push(Item::Compute {
        expr: workspace.bind_output(expr, items.len()),
        result_type: result_type.clone(),
    });
    let mut layout = plan.output.columns().to_vec();
    layout.push(ColumnDesc::new(result_type, true));
    let output = RowLayout::new(columns[start..].to_vec());
    let right_layout = RowLayout::new(columns.split_off(end));
    let Node { kind: OperatorKind::Join {
        mut outer,
        inner: Inner::Table(table),
        mut condition,
        ..
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(plan),
        condition: optional,
        ..
    }, .. } = outer.as_mut()
    else {
        unreachable!()
    };
    let lookup = if let Some(path) = index {
        Node::draft(OperatorKind::Scan {
            table,
            access: merge_group::scan(path),
        })
    } else {
        let scan = Node::draft(OperatorKind::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        });
        merge_group::sort(scan, right_layout.clone(), std::iter::once(rhs), 0)
    };
    let projected = std::mem::replace(&mut plan.root, Node::draft(OperatorKind::OneRow));
    let sorted = merge_group::sort(
        projected,
        RowLayout::new(layout),
        std::iter::once(InputSlot(n)),
        0,
    );
    condition.predicates = Default::default();
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(sorted),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: lookup,
            output: right_layout,
        })),
        method: JoinMethod::Merge {
            keys: vec![(InputSlot(n), rhs)],
        },
        condition,
    });
    // Remove the private sort key so all upstream slot numbers stay valid.
    plan.root = Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(
            (0..n)
                .chain(n + 1..n + 1 + right.len())
                .map(|i| Item::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    });
    plan.output = output;
    optional.output = JoinOutput::Matches;
    optional.predicates = Default::default();
    optional.reuse = InnerReuse::Scan;
    *root = *outer;
    Ok(())
}
