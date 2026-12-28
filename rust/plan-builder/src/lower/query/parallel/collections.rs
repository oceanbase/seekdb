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
use super::{AggregateExpr as Agg, Node, PlanCatalog};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use physical_plan::{Projection, ProjectionItem, ScanAccess};
use sql_types::{ColumnDesc, Oid, RowLayout};

fn safe(expr: &PhysicalExpr) -> bool {
    match expr.kind() {
        Kind::Input(_) | Kind::Constant(_) => true,
        Kind::Convert { input } => {
            let target = expr.result_type().oid();
            let source = input.result_type();
            let text = matches!(target, Oid::TEXT | Oid::BYTEA)
                && (source.is_signed_integer()
                    || matches!(source.oid(), Oid::TEXT | Oid::VARCHAR | Oid::UNKNOWN));
            let numeric = source.is_signed_integer()
                && matches!(target, Oid::INT8 | Oid::FLOAT8 | Oid::NUMERIC);
            (text || numeric) && safe(input)
        }
        Kind::Call {
            function,
            arguments,
            ..
        } => {
            use sql_types::postgres::builtins::procedure::*;
            matches!(
                function.oid(),
                INT8_FROM_INT2
                    | INT8_FROM_INT4
                    | FLOAT8_FROM_INT2
                    | FLOAT8_FROM_INT4
                    | FLOAT8_FROM_INT8
                    | NUMERIC_FROM_INT2
                    | NUMERIC_FROM_INT4
                    | NUMERIC_FROM_INT8
            ) && arguments.iter().all(|arg| safe(arg))
        }
        Kind::Array { inputs, .. } => inputs
            .iter()
            .all(|i| i.result_type().is_signed_integer() && safe(i)),
        _ => false,
    }
}

fn simple<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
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

use optimizer::{
    LogicalOperator,
    physical_planner::aggregate::collections::{Parallel, Source},
};

pub(in crate::lower::query) fn take(mut node: &mut LogicalOperator<'_>) -> Option<Box<Parallel>> {
    use LogicalOperator::*;
    loop {
        match node {
            Project { input, .. }
            | Limit { input, .. }
            | Filter { input, .. }
            | Order { input, .. }
            | Inline {
                input,
                lateral: false,
                ..
            } => node = input,
            Aggregate {
                strategy: Some(plan),
                input,
                ..
            } => {
                if plan.parallel.is_some() {
                    return plan.parallel.take();
                }
                node = input;
            }
            _ => return None,
        }
    }
}

pub(in crate::lower::query) fn rewrite<C: PlanCatalog>(
    node: &mut Node<C::Table, C::Index>,
    catalog: &C,
    plan: &mut Option<Box<Parallel>>,
) -> Result<(), C::Error> {
    match node {
        Node::Projection { input, .. }
        | Node::ProjectSet { input, .. }
        | Node::Sort { input, .. }
        | Node::Aggregate { input, .. }
        | Node::Filter { input, .. }
        | Node::Limit { input, .. } => rewrite(input, catalog, plan)?,
        _ => return Ok(()),
    }
    // A sorted group emits rows in key order. A prefix projection can
    // forward that order unchanged through an expanded view.
    if let Node::Sort {
        input,
        keys,
        presorted: 0,
        window_order: false,
        ..
    } = node
    {
        if grouped_in_order(input, keys) {
            *node = *std::mem::replace(input, Box::new(Node::OneRow));
        }
        return Ok(());
    }
    let Node::Aggregate {
        input,
        hashed,
        input_layout,
        keys,
        sets,
        expressions,
    } = node
    else {
        return Ok(());
    };
    if !sets.is_empty() || plan.is_none() {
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
        if let Node::Projection { input: source, .. } = &mut **input {
            if simple(source).is_some()
                && matches!(
                    plan.as_deref(),
                    Some(Parallel {
                        source: Source::Records,
                        ..
                    })
                )
            {
                let scan = plan.take().ok_or(optimizer::Unsupported)?.scan;
                let child = std::mem::replace(source, Box::new(Node::OneRow));
                **source = Node::Gather {
                    mode: physical_plan::GatherMode::Ranges,
                    input: child,
                    splits: scan.splits,
                    leader_end: None,
                    keys: vec![],
                };
            }
        }
        return Ok(());
    }
    let source = match &**input {
        Node::Sort {
            input, keys: order, ..
        } if order.len() == keys.len() => &**input,
        source => source,
    };
    let (table, append) = match plan.as_deref().map(|p| &p.source) {
        Some(Source::Table(index)) => {
            let Some(table) = simple(source) else {
                return Ok(());
            };
            (Some((table, *index)), false)
        }
        Some(Source::Append) => {
            let Node::Projection {
                input,
                expressions: Projection::Expressions { items, .. },
            } = source
            else {
                return Ok(());
            };
            let Node::Append { children } = &**input else {
                return Ok(());
            };
            if !keys.is_empty()
                || !expressions.iter().all(|e| matches!(e, Agg::Call(_)))
                || items
                    .iter()
                    .any(|item| matches!(item,ProjectionItem::Compute{expr,..} if !safe(expr)))
                || children
                    .iter()
                    .any(|child| child.forwarded_scan().is_none())
            {
                return Ok(());
            }
            (None, true)
        }
        _ => return Ok(()),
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
            Agg::Call(ref call) if append => {
                let Some((worker, leader)) = call.parallel_calls(output) else {
                    return Ok(());
                };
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
            Agg::User {
                ref program,
                slot,
                filter: None,
                ref order,
                distinct: false,
                ..
            } if order.is_empty() => {
                use physical_plan::TransitionPhase;
                let TransitionPhase::Splittable(leader) = &program.phase else {
                    return Ok(());
                };
                collection = true;
                columns.push(ColumnDesc::new(program.state_oid.sql_type(), true));
                let mut worker = (**program).clone();
                worker.phase = TransitionPhase::Partial;
                worker.finish = None;
                let user = |program, slot| Agg::User {
                    program,
                    slot,
                    filter: None,
                    order: Vec::new(),
                    distinct: false,
                    presorted: false,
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
    let scan = plan.take().ok_or(optimizer::Unsupported)?.scan;
    let index = match table {
        Some((table, Some(index))) => Some(catalog.bind_index(table, index)?),
        _ => None,
    };
    let mut source = std::mem::replace(input, Box::new(Node::OneRow));
    if let Node::Sort { input, .. } = *source {
        source = input;
    }
    if let (Some(index), Node::Projection { input, .. }) = (index, &mut *source) {
        if let Node::Scan { access, .. } = &mut **input {
            *access = ScanAccess::Secondary {
                index,
                key: physical_plan::IndexSearch::Tuple(physical_plan::TupleSearch {
                    heap: None,
                    bound: Vec::new(),
                    comparison: query::Comparison::Eq,
                    bitmap: false,
                }),
            };
        }
    }
    *hashed = !keys.is_empty();
    let local = Node::Aggregate {
        input: source,
        input_layout: input_layout.clone(),
        hashed: *hashed,
        keys: std::mem::replace(keys, final_keys),
        sets: vec![],
        expressions: partial,
    };
    **input = Node::Gather {
        mode: physical_plan::GatherMode::Ranges,
        input: Box::new(local),
        splits: scan.splits,
        leader_end: scan.leader_end,
        keys: vec![],
    };
    *expressions = combine;
    *input_layout = RowLayout::new(columns).into();
    Ok(())
}

fn grouped_in_order<T, I>(mut node: &Node<T, I>, order: &[physical_plan::SortKey]) -> bool {
    while let Node::Projection {
        input,
        expressions: Projection::Prefix(width),
    } = node
    {
        if order.iter().any(|key| key.slot.0 >= *width) {
            return false;
        }
        node = input;
    }
    let Node::Aggregate {
        keys,
        sets,
        expressions,
        hashed: false,
        ..
    } = node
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
