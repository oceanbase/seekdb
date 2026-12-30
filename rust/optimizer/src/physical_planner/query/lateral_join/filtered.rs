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

//! Plan repeated reads of a derived scan with a constant restriction.
//! Keep the restriction at the scan even if its projected input vanished.
use physical_plan::OperatorKind;
use super::super::{LogicalPlan, PlanCatalog};
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use query::{ColumnRef, Expr};

pub(in super::super) fn columns(node: &LogicalPlan<'_>) -> Option<Vec<Option<u64>>> {
    let LogicalPlan::Join {
        right,
        kind: query::JoinKind::Inner,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalPlan::Project { columns, .. } = &**input else {
        return None;
    };
    columns
        .iter()
        .map(|c| match &c.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                Some(Some(v.catalog_id()?.0))
            }
            Expr::SignedInteger { .. } => Some(None),
            _ => None,
        })
        .collect()
}

pub(in super::super) fn apply<C: PlanCatalog>(
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    keys: &[Option<u64>],
    catalog: &C,
) -> Result<(), C::Error> {
    let [left, right] = slots else { return Ok(()) };
    let n = left.len();
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = root
    else {
        return Ok(());
    };
    if !items
        .iter()
        .all(|item| matches!(item, Item::Constant(..)) || matches!(item,Item::Forward(i) if i.0<n))
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(q),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &mut **input
    else {
        return Ok(());
    };
    if c.lateral
        || c.parent_width != 0
        || c.output != JoinOutput::Matches
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
        || shape::full_scan(outer).is_none()
        || keys.len() != right.len()
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items: fields, .. },
    }, .. } = &mut q.root
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Filter {
        input: scan,
        predicates,
    }, .. } = &mut **input
    else {
        return Ok(());
    };
    if shape::full_scan(scan).is_none()
        || !fields
            .iter()
            .all(|f| matches!(f, Item::Constant(..) | Item::Forward(_)))
    {
        return Ok(());
    }
    let mut local = true;
    for p in predicates.iter() {
        let test = match p.kind() {
            Kind::IsNotNull(value) => value,
            _ => p,
        };
        if !dependent::simple(test) {
            return Ok(());
        }
        p.visit_inputs(&mut |_| local = false);
    }
    if !local || predicates.is_empty() {
        return Ok(());
    }
    if qualify::unconditional(c) {
        c.reuse = InnerReuse::Materialize;
        return Ok(());
    }
    let [test] = c.predicates.as_slice() else {
        return Ok(());
    };
    let Some((query::Comparison::Eq, a, b)) = product::operands(test) else {
        return Ok(());
    };
    let (key, expr) = if a.input_slot().is_some_and(|i| i.0 >= n) {
        (a, b)
    } else {
        (b, a)
    };
    let Some(pos) = key.input_slot().and_then(|i| i.0.checked_sub(n)) else {
        return Ok(());
    };
    let (Some(Some(id)), Some(Item::Forward(column)), Some(desc)) =
        (keys.get(pos), fields.get(pos), q.output.columns().get(pos))
    else {
        return Ok(());
    };
    let mut external = false;
    expr.visit_inputs(&mut |slot| external |= slot.0 >= n);
    if external
        || !dependent::simple(expr)
        || key.result_type() != expr.result_type()
        || !catalog.index_scans_enabled()
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Scan { table, access }, .. } = &mut **scan else {
        return Ok(());
    };
    let Some(path) = catalog
        .strict_point_index(table, *id)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(());
    };
    let slot = if let Some(slot) = expr.input_slot() {
        slot
    } else {
        let mut items: Vec<_> = (0..n).map(|i| Item::Forward(InputSlot(i))).collect();
        items.push(Item::Compute {
            expr: expr.clone(),
            result_type: expr.result_type().clone(),
        });
        **outer = Node::draft(OperatorKind::Projection {
            input: std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow))),
            expressions: Projection::from_items(items, 0),
        });
        InputSlot(n)
    };
    *access = ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Outer {
            slot,
            position: 0,
            covered: true,
        },
    };
    *fields = vec![Item::Forward(*column)];
    q.output = RowLayout::new(vec![desc.clone()]);
    c.predicates = Default::default();
    c.reuse = InnerReuse::Scan;
    c.lateral = true;
    Ok(())
}

/// When the left input supplies only a filtered key, buffering it avoids
/// retaining all columns of the other scan. Swap the slots of both the
/// comparison and the parent projection. Keep single-pass joins as they are.
pub(in super::super) fn buffer_key<T, I>(
    plan: &mut PhysicalPlan<T, I>,
    slots: &[Vec<u64>],
) -> Option<()> {
    let [left, right] = slots else { return None };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut plan.root
    else {
        return None;
    };
    let [Item::Forward(key)] = items.as_mut_slice() else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &**input
    else {
        return None;
    };
    if key.0 >= left.len()
        || c.lateral
        || c.left_nulls.is_some()
        || c.parent_width != 0
        || !c.on_probes.is_empty()
        || c.output != JoinOutput::Matches
        || c.reuse != InnerReuse::Materialize
    {
        return None;
    }
    let Node { kind: OperatorKind::Filter {
        input: scan,
        predicates,
    }, .. } = &**outer
    else {
        return None;
    };
    shape::full_scan(scan)?;
    if predicates.is_empty()
        || !predicates.iter().all(|p| {
            matches!(p.kind(), Kind::IsNotNull(v) if v.input_slot().is_some_and(|i| i.0 < left.len()))
        })
    {
        return None;
    }
    let [test] = c.predicates.as_slice() else {
        return None;
    };
    let (query::Comparison::Eq, a, b) = product::operands(test)? else {
        return None;
    };
    let (a, b) = (a.input_slot()?, b.input_slot()?);
    if !((a == *key && b.0 >= left.len()) || (b == *key && a.0 >= left.len())) {
        return None;
    }
    let test = remap(test, &|i| {
        if i == key.0 {
            Some(right.len())
        } else {
            i.checked_sub(left.len())
        }
    })?;
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        condition: c,
        ..
    }, .. } = &mut **input
    else {
        unreachable!()
    };
    let root = Node::draft(OperatorKind::Projection {
        input: std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow))),
        expressions: Projection::from_items(vec![Item::Forward(*key)], 0),
    });
    let build = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: plan.output.clone(),
    }));
    **outer = super::super::outer_node(std::mem::replace(inner, build));
    c.predicates = physical_expr::ExpressionGroup::predicates(vec![test]);
    *key = InputSlot(right.len());
    Some(())
}
