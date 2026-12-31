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

//! An outer slot is constant throughout one invocation of a lateral
//! subquery. A projection that merely forwards such slots can also move
//! above a strict inner join, allowing its base scan to be shared.
use physical_plan::OperatorKind;
use super::super::{scan_cost, LogicalPlan, PhysicalExprBuilder, PlanCatalog};
use super::*;
use query::{Comparison, Predicate};

pub(in super::super) fn simplify_order<T, I>(node: &mut Node<T, I>, width: usize) {
    let Node { kind: OperatorKind::Sort {
        input,
        keys,
        presorted: 0,
        window_order: false,
        ..
    }, .. } = node
    else {
        return;
    };
    let Some((Node { kind: OperatorKind::BindOuter { .. }, .. }, items)) = shape::projection(input) else {
        return;
    };
    keys.retain(
        |key| !matches!(items.get(key.slot.0), Some(Item::Forward(slot)) if slot.0 < width),
    );
    if keys.is_empty() {
        *node = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
    }
}

pub(in super::super) fn fits<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    filters: &[Predicate],
    catalog: &C,
) -> Result<bool, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return Ok(false);
    };
    let LogicalPlan::Scan {
        table: driver,
        lock: None,
        ..
    } = left.as_ref()
    else {
        return Ok(false);
    };
    if !on_probes.is_empty() || !filters.iter().chain(conditions).any(|p| {
        matches!(p, Predicate::Compare { operator, .. } if matches!(crate::access::key_comparison(*operator),
            Some(Comparison::Lt | Comparison::Gt | Comparison::Le | Comparison::Ge | Comparison::Ne)))
    }) {
        return Ok(false);
    }
    let scan = match right.as_ref() {
        LogicalPlan::Inline {
            input,
            lateral: true,
            ..
        } => {
            let block = match input.as_ref() {
                LogicalPlan::Order { input, .. } => input.as_ref(),
                n => n,
            };
            let LogicalPlan::Project { input, .. } = block else {
                return Ok(false);
            };
            input.as_ref()
        }
        n => n,
    };
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = scan
    else {
        return Ok(false);
    };
    if table.sampling.is_some()
        || table.index_hints.is_some()
        || !catalog.analyzed_rows(driver)?.is_some_and(|n| n > 1.0)
    {
        return Ok(false);
    }
    let (Some(rows), Some(slots), Some(limit)) = (
        catalog.analyzed_rows(table)?,
        catalog.scan_width(table),
        catalog.work_mem_bytes(),
    ) else {
        return Ok(false);
    };
    Ok(scan_cost::fits_buffer(
        rows,
        catalog.estimated_payload(table)?,
        slots,
        limit,
    ))
}

// A scan may hide row security, virtual expressions or a composite
// storage source. Do not move their evaluation across the join.
pub(in super::super) fn cacheable<C: PlanCatalog>(
    node: &Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<bool, C::Error> {
    let Node { kind: OperatorKind::Join { inner, .. }, .. } = node else {
        return Ok(false);
    };
    let table = match inner {
        Inner::Table(table) => table,
        Inner::Query(plan) => {
            let Some((Node { kind: OperatorKind::BindOuter { input }, .. }, _)) = shape::projection(&plan.root) else {
                return Ok(false);
            };
            let Node { kind: OperatorKind::Scan { table, .. }, .. } = input.as_ref() else {
                return Ok(false);
            };
            table
        }
    };
    catalog.can_prefilter_scan(table)
}

pub(in super::super) fn apply<T, I>(
    node: &mut Node<T, I>,
    slots: &[Vec<u64>],
    filters: &mut Vec<Predicate>,
) -> Option<()> {
    let [left, right] = slots else { return None };
    let width = left.len();
    let Node { kind: OperatorKind::Join {
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        condition,
        ..
    }, .. } = node
    else {
        return None;
    };
    if condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || !matches!(condition.reuse, InnerReuse::Scan | InnerReuse::Materialize)
        || !matches!(
            condition.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
    {
        return None;
    }
    // A WHERE comparison against the right side cannot retain its null
    // extension. A LEFT JOIN's own ON comparison offers no such guarantee.
    let test = match filters.as_slice() {
        [test] if qualify::unconditional(condition) => PhysicalExprBuilder::join(vec![left, right])
            .predicate(test)
            .ok()?,
        [] if condition.output == JoinOutput::Matches && condition.predicates.len() == 1 => {
            condition.predicates[0].clone()
        }
        _ => return None,
    };
    let (op, a, b) = physical_plan::integer_slot_comparison(&test)?;
    if op == Comparison::Eq || (a.0 < width) == (b.0 < width) {
        return None;
    }
    let mut project = None;
    let test = match inner {
        Inner::Table(_) if !condition.lateral => test,
        Inner::Query(plan) if condition.lateral => {
            let (Node { kind: OperatorKind::BindOuter { input }, .. }, items) = shape::projection(&plan.root)? else {
                return None;
            };
            if shape::full_scan(input).is_none()
                || items.len() != right.len()
                || !items.iter().all(|item| matches!(item, Item::Forward(_)))
            {
                return None;
            }
            let mapped = remap(&test, &|i| {
                if i < width {
                    return Some(i);
                }
                let Item::Forward(slot) = items.get(i - width)? else {
                    return None;
                };
                (slot.0 >= width).then_some(slot.0)
            })?;
            let projection = (0..width)
                .map(|i| Item::Forward(InputSlot(i)))
                .chain(items.iter().cloned())
                .collect();
            project = Some(Projection::from_items(projection, 0));
            let Node { kind: OperatorKind::Projection { input, .. }, .. } = std::mem::replace(&mut plan.root, Node::draft(OperatorKind::OneRow))
            else {
                unreachable!()
            };
            let Node { kind: OperatorKind::BindOuter { input }, .. } = *input else {
                unreachable!()
            };
            let Node { kind: OperatorKind::Scan { table, .. }, .. } = *input else {
                unreachable!()
            };
            *inner = Inner::Table(table);
            condition.lateral = false;
            mapped
        }
        _ => return None,
    };
    filters.clear();
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![test]);
    condition.output = JoinOutput::Matches;
    condition.reuse = InnerReuse::Materialize;
    if let Some(expressions) = project {
        *node = Node::draft(OperatorKind::Projection {
            input: Box::new(std::mem::replace(node, Node::draft(OperatorKind::OneRow))),
            expressions,
        });
    }
    Some(())
}

// Bypass the LATERAL output map only when the parent is also a pure
// forwarding projection. Retain repetitions and omit hidden scan slots.
pub(in super::super) fn compose<T, I>(node: &mut Node<T, I>) {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items: output,
                memo_slots: 0,
                ..
            },
    }, .. } = node
    else {
        return;
    };
    let Node { kind: OperatorKind::Projection {
        input: join,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = input.as_mut()
    else {
        return;
    };
    if !items.iter().all(|item| matches!(item, Item::Forward(_)))
        || !output
            .iter()
            .all(|item| matches!(item, Item::Forward(slot) if slot.0 < items.len()))
    {
        return;
    }
    for item in output {
        let Item::Forward(slot) = item else {
            unreachable!()
        };
        *item = items[slot.0].clone();
    }
    **input = std::mem::replace(join.as_mut(), Node::draft(OperatorKind::OneRow));
}
