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

//! Split unordered collection aggregates at a heap scan. Keep SQL evaluation
//! that needs a session, including anonymous row construction, on the leader.
use physical_plan::OperatorKind;
use super::{AggregateExpr as Agg, Node, PlanCatalog};
use physical_plan::{Projection, ProjectionItem, ScanAccess};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::{ColumnDesc, Oid, RowLayout};

fn safe(expr: &PhysicalExpr) -> bool {
    match expr.kind() {
        Kind::Input(_) | Kind::Constant(_) => true,
        Kind::Convert { input } => {
            let target = expr.result_type().oid();
            let source = input.result_type();
            let text = matches!(target, Oid::TEXT | Oid::BYTEA)
                && (source.is_signed_integer() || matches!(source.oid(), Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN));
            let numeric = source.is_signed_integer() && matches!(target, Oid::INT8 | Oid::FLOAT8 | Oid::NUMERIC);
            (text || numeric) && safe(input)
        }
        Kind::Call { function, arguments, .. } => {
            use sql_types::postgres::builtins::procedure::*;
            matches!(function.oid(),
                INT8_FROM_INT2 | INT8_FROM_INT4 | FLOAT8_FROM_INT2 | FLOAT8_FROM_INT4 |
                FLOAT8_FROM_INT8 | NUMERIC_FROM_INT2 | NUMERIC_FROM_INT4 | NUMERIC_FROM_INT8)
                && arguments.iter().all(|arg| safe(arg))
        }
        Kind::Array { inputs, .. } => inputs
            .iter()
            .all(|i| i.result_type().is_signed_integer() && safe(i)),
        _ => false,
    }
}

fn simple<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let table = super::super::shape::full_scan(input)?;
    items
        .iter()
        .all(|i| match i {
            ProjectionItem::Compute { expr, .. } => safe(expr),
            _ => true,
        })
        .then_some(table)
}

pub(in crate::physical_planner::query) fn rewrite<C: PlanCatalog>(
    node: &mut Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    match node {
        Node { kind: OperatorKind::Projection { input, .. }, .. }
        | Node { kind: OperatorKind::ProjectSet { input, .. }, .. }
        | Node { kind: OperatorKind::Sort { input, .. }, .. }
        | Node { kind: OperatorKind::Aggregate { input, .. }, .. }
        | Node { kind: OperatorKind::Filter { input, .. }, .. }
        | Node { kind: OperatorKind::Limit { input, .. }, .. } => rewrite(input, catalog)?,
        _ => return Ok(()),
    }
    // A sorted group emits rows in key order. A prefix projection can
    // forward that order unchanged through an expanded view.
    if let Node { kind: OperatorKind::Sort {
        input,
        keys,
        presorted: 0,
        window_order: false,
        ..
    }, .. } = node
    {
        if grouped_in_order(input, keys) {
            *node = *std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
        }
        return Ok(());
    }
    let Node { kind: OperatorKind::Aggregate {
        input,
        hashed,
        input_layout,
        keys,
        sets,
        expressions,
    }, .. } = node
    else {
        return Ok(());
    };
    if !sets.is_empty() || !keys.is_empty() && !catalog.hash_aggregation_enabled() {
        return Ok(());
    }
    if expressions.iter().any(|a| {
        matches!(
            a,
            Agg::ArrayAgg {
                element: Oid::RECORD,
                ..
            }
        )
    }) {
        // Anonymous records have no transferable descriptor. Gather the
        // projected base columns and construct each record in the parent.
        if let Node { kind: OperatorKind::Projection { input: source, .. }, .. } = &mut **input {
            if let Some(table) = simple(source) {
                if let Some(scan) = catalog.parallel_scan(table, false, false, 1)? {
                    let child = std::mem::replace(source, Box::new(Node::draft(OperatorKind::OneRow)));
                    **source = Node::draft(OperatorKind::Gather {
                        mode: physical_plan::GatherMode::Ranges,
                        input: child,
                        splits: scan.splits,
                        leader_end: None,
                        keys: vec![],
                    });
                }
            }
        }
        return Ok(());
    }
    let source = match &**input {
        Node { kind: OperatorKind::Sort {
            input, keys: order, ..
        }, .. } if order.len() == keys.len() => &**input,
        source => source,
    };
    let (table, append) = if let Some(table) = simple(source) {
        (table, None)
    } else if let Node { kind: OperatorKind::Projection {
        input, expressions: Projection::Expressions { items, .. },
    }, .. } = source {
        let Node { kind: OperatorKind::Append { children }, .. } = &**input else { return Ok(()) };
        if !keys.is_empty() || !expressions.iter().all(|e| matches!(e, Agg::Call(_)))
            || items.iter().any(|item| matches!(item, ProjectionItem::Compute { expr, .. } if !safe(expr))) {
            return Ok(());
        }
        // Every branch needs a worker-safe scan. The ranges from one
        // branch cover the full locator domain of every other branch.
        let mut candidate: Option<(_, crate::physical_planner::ParallelScan)> = None;
        for child in children {
            let Some((table, _)) = child.forwarded_scan() else { return Ok(()) };
            let Some(scan) = catalog.parallel_scan(table, false, true, children.len())? else { return Ok(()) };
            if candidate.as_ref().is_none_or(|(_, best)| best.splits.len() < scan.splits.len()) {
                candidate = Some((table, scan));
            }
        }
        let Some((table, scan)) = candidate else { return Ok(()) };
        (table, Some(scan))
    } else {
        return Ok(());
    };
    if !keys.iter().all(|k| {
        input_layout
            .column(k.slot.0)
            .is_some_and(|c| c.sql_type.is_signed_integer())
    }) {
        return Ok(());
    }
    let mut columns = Vec::new();
    let mut partial = Vec::new();
    let mut combine = Vec::new();
    let mut final_keys = keys.clone();
    for key in &mut final_keys {
        let Some(i) = expressions
            .iter()
            .position(|a| matches!(a, Agg::GroupKey(s) if *s == key.slot))
        else {
            return Ok(());
        };
        key.slot = InputSlot(i);
    }
    let mut collection = false;
    for (i, expr) in expressions.iter().enumerate() {
        let output = InputSlot(i);
        let column = ColumnDesc::new(Oid::BYTEA.sql_type(), true);
        match *expr {
            Agg::Call(ref call) if append.is_some() => {
                let Some((worker, leader)) = call.parallel_calls(output) else { return Ok(()) };
                collection = true;
                columns.push(column);
                partial.push(Agg::Call(worker));
                combine.push(Agg::Call(leader));
            }
            Agg::GroupKey(slot) => {
                let Some(col) = input_layout.column(slot.0) else {
                    return Ok(());
                };
                columns.push(col.clone());
                partial.push(Agg::GroupKey(slot));
                combine.push(Agg::GroupKey(output));
            }
            Agg::User { ref program, slot, filter: None, ref order, distinct: false, .. } if order.is_empty() => {
                use physical_plan::TransitionPhase;
                let TransitionPhase::Splittable(leader) = &program.phase else { return Ok(()) };
                collection = true;
                columns.push(ColumnDesc::new(program.state_oid.sql_type(), true));
                let mut worker = (**program).clone();
                worker.phase = TransitionPhase::Partial;
                worker.finish = None;
                let user = |program, slot| Agg::User {
                    program, slot, filter: None, order: Vec::new(), distinct: false, presorted: false,
                };
                partial.push(user(std::sync::Arc::new(worker), slot));
                combine.push(user(leader.clone(), output));
            }
            Agg::StringAgg { slot, delimiter } => {
                collection = true;
                columns.push(column);
                partial.push(Agg::PartialString { slot, delimiter });
                combine.push(Agg::CombineString(output));
            }
            Agg::ArrayAgg {
                slot,
                element,
                ref order,
                filter: None,
                distinct: false,
            } if order.is_empty()
                && matches!(
                    element,
                    Oid::INT2
                        | Oid::INT4
                        | Oid::INT8
                        | Oid::TEXT
                        | Oid::BYTEA
                        | Oid::INT2_ARRAY
                        | Oid::INT4_ARRAY
                        | Oid::INT8_ARRAY
                ) =>
            {
                collection = true;
                columns.push(column);
                partial.push(Agg::PartialArray { slot, element });
                combine.push(Agg::CombineArray {
                    slot: output,
                    element,
                });
            }
            _ => return Ok(()),
        }
    }
    if !collection {
        return Ok(());
    }
    let is_append = append.is_some();
    let mut scan = match append {
        Some(scan) => scan,
        None => {
            let Some(scan) = catalog.parallel_scan(table, false, keys.is_empty(), 1)? else { return Ok(()) };
            scan
        }
    };
    let index = match source {
        Node { kind: OperatorKind::Projection { expressions: Projection::Expressions { items, .. }, .. }, .. }
            if !is_append && keys.is_empty() && catalog.index_scans_enabled() => match items.as_slice() {
                [ProjectionItem::Forward(slot)] => catalog.parallel_aggregate_index(table, slot.0, &mut scan)?,
                _ => None,
            },
        _ => None,
    };
    let mut source = std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
    if let Node { kind: OperatorKind::Sort { input, .. }, .. } = *source {
        source = input;
    }
    if let (Some(index), Node { kind: OperatorKind::Projection { input, .. }, .. }) = (index, &mut *source) {
        if let Node { kind: OperatorKind::Scan { access, .. }, .. } = &mut **input {
            *access = ScanAccess::Secondary { index, key: physical_plan::IndexSearch::Tuple(physical_plan::TupleSearch {
                heap: None, bound: Vec::new(), comparison: query::Comparison::Eq, bitmap: false,
            }) };
        }
    }
    *hashed = !keys.is_empty();
    let local = Node::draft(OperatorKind::Aggregate {
        input: source,
        input_layout: input_layout.clone(),
        hashed: *hashed,
        keys: std::mem::replace(keys, final_keys),
        sets: vec![],
        expressions: partial,
    });
    **input = Node::draft(OperatorKind::Gather {
        mode: physical_plan::GatherMode::Ranges,
        input: Box::new(local),
        splits: scan.splits,
        leader_end: scan.leader_end,
        keys: vec![],
    });
    *expressions = combine;
    *input_layout = RowLayout::new(columns).into();
    Ok(())
}

fn grouped_in_order<T, I>(mut node: &Node<T, I>, order: &[physical_plan::SortKey]) -> bool {
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(width),
    }, .. } = node
    {
        if order.iter().any(|key| key.slot.0 >= *width) {
            return false;
        }
        node = input;
    }
    let Node { kind: OperatorKind::Aggregate {
        keys,
        sets,
        expressions,
        hashed: false,
        ..
    }, .. } = node
    else {
        return false;
    };
    sets.is_empty() && order.len() <= keys.len() && order.iter().zip(keys).all(|(output, input)| {
        matches!(expressions.get(output.slot.0), Some(Agg::GroupKey(slot)) if *slot == input.slot)
            && input.comparison == output.comparison
            && input.descending == output.descending
            && input.nulls_first == output.nulls_first
    })
}
