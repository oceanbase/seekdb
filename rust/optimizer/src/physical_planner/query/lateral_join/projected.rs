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

//! Follow forwarded keys through projected joins without lifting a
//! constant out of an input that can later be null-extended.
use physical_plan::OperatorKind;
use super::*;
use crate::physical_planner::PlanCatalog;
use physical_plan::{IndexSearch, ScanAccess};

fn fields<T, I>(mut node: &Node<T, I>) -> Option<&[Item]> {
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(_),
    }, .. } = node
    {
        node = input;
    }
    let Node { kind: OperatorKind::Projection {
        expressions: Projection::Expressions { items, .. },
        input,
    }, .. } = node
    else {
        return None;
    };
    matches!(**input, Node { kind: OperatorKind::Scan { .. }, .. }).then_some(items)
}

pub(in super::super) fn replace(
    e: &Arc<PhysicalExpr>,
    col: InputSlot,
    value: &values::ScalarValue,
    probe: usize,
    physical: InputSlot,
) -> Option<Arc<PhysicalExpr>> {
    let ty = e.result_type().clone();
    if let Some(i) = e.input_slot() {
        return if i == col {
            Some(PhysicalExpr::constant(value.clone(), ty))
        } else if i.0 == probe {
            Some(PhysicalExpr::input(physical, ty))
        } else {
            None
        };
    }
    let kind = e
        .try_map_children(|c| replace(&c, col, value, probe, physical).ok_or(()))
        .ok()?;
    PhysicalExpr::try_new(kind, ty).ok()
}

pub(in super::super) fn reduce<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let [left, right] = slots else { return Ok(()) };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Query(side),
        condition: top,
        method: strategy,
    }, .. } = root
    else {
        return Ok(());
    };
    if !matches!(top.output, JoinOutput::PreserveLeft { .. })
        || top.lateral
        || !matches!(strategy, JoinMethod::NestedLoop { probe: None })
        || !matches!(driver.as_ref(), Node { kind: OperatorKind::Scan { .. }, .. } | Node { kind: OperatorKind::Values { .. }, .. })
    {
        return Ok(());
    }
    let Some(parent) = equality(top, left.len()) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut side.root else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method,
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.lateral
        || !matches!(method, JoinMethod::NestedLoop { probe: None })
    {
        return Ok(());
    }
    let Some(items) = fields(outer) else {
        return Ok(());
    };
    let width = match outer.as_ref() {
        Node { kind: OperatorKind::Projection {
            expressions: Projection::Prefix(n),
            ..
        }, .. } => *n,
        _ => items.len(),
    };
    let Some((x, y)) = equality(condition, width) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection {
        expressions: Projection::Expressions { items: columns, .. },
        input,
    }, .. } = &mut inner.root
    else {
        return Ok(());
    };
    let Some(Item::Forward(physical)) = columns.get(y.0) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan {
        table,
        access: path,
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    match items.get(x.0) {
        // A forwarded single key needs no heap columns. Preserve the
        // parent projection, including the null mask on unmatched rows.
        Some(Item::Forward(_))
            if columns.len() == 1
                && matches!(driver.as_ref(), Node { kind: OperatorKind::Values { .. }, .. })
                && catalog.index_scans_enabled() =>
        {
            let Some(index) = catalog.positive_key_index(table, physical.0)? else {
                return Ok(());
            };
            *path = ScanAccess::Secondary {
                index,
                key: IndexSearch::Outer {
                    slot: x,
                    position: 0,
                    covered: true,
                },
            };
            condition.lateral = true;
            condition.reuse = InnerReuse::Scan;
            top.reuse = InnerReuse::Materialize;
        }
        // A constant projected below the lower join is valid for every
        // real row of its preserved input, never for a miss of the top join.
        Some(Item::Constant(value, _))
            if matches!(driver.as_ref(), Node { kind: OperatorKind::Scan { .. }, .. })
                && columns.iter().all(|v| matches!(v, Item::Forward(_))) =>
        {
            let Some(test) = replace(&condition.predicates[0], x, value, width + y.0, *physical)
            else {
                return Ok(());
            };
            let source = std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
            **input = Node::draft(OperatorKind::Filter {
                input: source,
                predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
            });
            condition.predicates = Default::default();
            condition.reuse = InnerReuse::Materialize;
            top.reuse = InnerReuse::Scan;
            *strategy = JoinMethod::HashPairs {
                keys: vec![parent],
                build_left: true,
                widths: (left.len(), right.len()),
            };
        }
        _ => {}
    }
    Ok(())
}
