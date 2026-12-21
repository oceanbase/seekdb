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
use super::super::{retained_group::full_scan, LogicalPlan, PlanCatalog};
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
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
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = root
    else {
        return Ok(());
    };
    if !items
        .iter()
        .all(|item| matches!(item, Item::Constant(_)) || matches!(item,Item::Forward(i) if i.0<n))
    {
        return Ok(());
    }
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    } = &mut **input
    else {
        return Ok(());
    };
    if c.lateral
        || c.parent_width != 0
        || c.output != JoinOutput::Matches
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
        || !full_scan(outer)
        || keys.len() != right.len()
    {
        return Ok(());
    }
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items: fields, .. },
    } = &mut q.root
    else {
        return Ok(());
    };
    let Node::Filter {
        input: scan,
        predicates,
    } = &mut **input
    else {
        return Ok(());
    };
    if !full_scan(scan)
        || !fields
            .iter()
            .all(|f| matches!(f, Item::Constant(_) | Item::Forward(_)))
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
    let Node::Scan { table, access } = &mut **scan else {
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
        **outer = Node::Projection {
            input: std::mem::replace(outer, Box::new(Node::OneRow)),
            expressions: Projection::Expressions {
                items,
                memo_slots: 0,
            },
        };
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
    c.predicates.clear();
    c.reuse = InnerReuse::Scan;
    c.lateral = true;
    Ok(())
}
