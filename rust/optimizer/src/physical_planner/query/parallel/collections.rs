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

//! Split aggregates across disjoint ranges. Keep SQL evaluation
//! that needs a session, including anonymous row construction, on the leader.
use physical_plan::OperatorKind;
use super::{AggregateExpr as Agg, Node, PlanCatalog, PrimaryKeySelection};
use physical_plan::{IndexSearch, PrimaryScan, Projection, ProjectionItem, ScanAccess};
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

// Standalone workers can evaluate built-in integer comparisons. Do not
// admit user-defined operators or expressions that need session services.
fn safe_filter(expr: &PhysicalExpr) -> bool {
    let operand = |arg: &PhysicalExpr| {
        arg.result_type().is_signed_integer()
            && matches!(arg.kind(), Kind::Input(_) | Kind::Constant(_) | Kind::Parameter { .. })
    };
    match expr.kind() {
        Kind::NativeCompare(_, _, left, right) => operand(left) && operand(right),
        Kind::Call { function, arguments, volatility, .. } => {
            *volatility == sql_types::postgres::routines::Volatility::Immutable
                && function.oid().0 < Oid::FIRST_USER.0
                && function.is_comparison() && function.row_function().is_none()
                && arguments.len() == 2 && arguments.iter().all(|arg| operand(arg))
        }
        Kind::IsNull(input) | Kind::IsNotNull(input) => operand(input),
        Kind::Truth(input) | Kind::Not(input) => safe_filter(input),
        Kind::And(inputs) | Kind::Or(inputs) => inputs.iter().all(|arg| safe_filter(arg)),
        _ => false,
    }
}

fn aggregate_scan<T, I>(node: &Node<T, I>) -> Option<(&T, &ScanAccess<I>)> {
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = node else { return None };
    if let Projection::Expressions { items, .. } = expressions {
        if items.iter().any(|item| matches!(item, ProjectionItem::Compute { expr, .. } if !safe(expr))) {
            return None;
        }
    }
    let scan = match &**input {
        Node { kind: OperatorKind::Filter { input, predicates }, .. }
            if predicates.iter().all(|expr| safe_filter(expr)) => &**input,
        child => child,
    };
    let Node { kind: OperatorKind::Scan { table, access }, .. } = scan else { return None };
    Some((table, access))
}

pub(in crate::physical_planner::query) fn rewrite<C: PlanCatalog>(
    node: &mut Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    rewrite_input(node, catalog, false)
}

fn rewrite_input<C: PlanCatalog>(
    node: &mut Node<C::Table, C::Index>,
    catalog: &C,
    bounded: bool,
) -> Result<(), C::Error> {
    match node {
        Node { kind: OperatorKind::Limit { input, .. }, .. } => rewrite_input(input, catalog, true)?,
        Node { kind: OperatorKind::Projection { input, .. }, .. } => rewrite_input(input, catalog, bounded)?,
        Node { kind: OperatorKind::ProjectSet { input, .. }, .. }
        | Node { kind: OperatorKind::Sort { input, .. }, .. }
        | Node { kind: OperatorKind::Aggregate { input, .. }, .. }
        | Node { kind: OperatorKind::Filter { input, .. }, .. } => rewrite(input, catalog)?,
        _ => return Ok(()),
    }
    // A sorted group emits rows in key order. A prefix projection can
    // forward that order unchanged through an expanded view.
    if let Node { kind: OperatorKind::Sort {
        input,
        keys,
        presorted,
        window_order: false,
        ..
    }, .. } = node
    {
        let prefix = grouped_prefix(input, keys);
        if prefix == keys.len() {
            *node = *std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
        } else if bounded && catalog.incremental_sort_enabled() {
            // Check after parallel planning. A hash finalization would
            // have destroyed the order of the worker-local aggregates.
            *presorted = (*presorted).max(prefix);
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
    if !sets.is_empty() || catalog.locks_rows() { return Ok(()); }
    let exact = expressions.iter().all(|expr| matches!(expr, Agg::Call(_) | Agg::GroupKey(_)));
    let merge = !keys.is_empty() && !*hashed && exact;
    if merge {
        // Range Gather Merge currently compares ascending signed integers
        // with the default operator and NULLs last. Keep each local sort.
        let Node { kind: OperatorKind::Sort { keys: order, presorted: 0, .. }, .. } = &**input else { return Ok(()) };
        if order.len() != keys.len() || order.iter().zip(keys.iter()).any(|(sort, key)| {
            sort.slot != key.slot || sort.descending || key.descending || sort.nulls_first
                || key.nulls_first || sort.comparison != key.comparison
                || key.comparison != sql_types::query::SortComparison::Default
        }) {
            return Ok(());
        }
    } else if !keys.is_empty() && !catalog.hash_aggregation_enabled() {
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
            if let Some((table, ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)))) = aggregate_scan(source) {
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
    let mut range = None;
    let mut private_hash = false;
    let (table, append) = if let Some((table, access)) = aggregate_scan(source) {
        match access {
            ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => {}
            ScanAccess::Secondary { index, key: IndexSearch::SignedRange { lower, upper } }
                if keys.is_empty() && exact => {
                range = Some((index, *lower, *upper));
            }
            _ => return Ok(()),
        }
        (table, None)
    } else if let Some((probe, _, build, _)) = source.unary_input().and_then(Node::counted_scans) {
        if !matches!(source, Node { kind: OperatorKind::Projection { expressions: Projection::Prefix(0), .. }, .. })
            || !keys.is_empty() || !expressions.iter().all(|e| matches!(e, Agg::Call(c) if c.is_row_count()))
            || !catalog.join_methods().hash {
            return Ok(());
        }
        let Some(scan) = catalog.parallel_scan(probe, false, true, 1)? else { return Ok(()) };
        if scan.splits.is_empty() { return Ok(()); }
        let Some(build_scan) = catalog.parallel_scan(build, false, true, 1)? else { return Ok(()) };
        private_hash = !catalog.join_methods().parallel_hash;
        if private_hash {
            // Each worker builds the entire inner table. The leader also
            // gets a share of the statement budget, even without a range.
            let workers = scan.splits.len() + 1;
            let worker_budget = sql_function::DEFAULT_MEMORY_BUDGET_BYTES / (workers + 1);
            // Counts charges 24 bytes per slot. Allow for doubling the
            // capacity and assume every build row has a distinct key.
            if build_scan.estimated_rows > (worker_budget / (2 * 24)) as f64 {
                return Ok(());
            }
        }
        (probe, Some(scan))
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
    let mut collection = false;
    for (i, expr) in expressions.iter().enumerate() {
        let output = InputSlot(i);
        let column = ColumnDesc::new(Oid::BYTEA.sql_type(), true);
        match *expr {
            Agg::Call(ref call) => {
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
    let mut final_keys = keys.clone();
    for key in &mut final_keys {
        // SELECT count(*) GROUP BY k still needs k between the two
        // aggregation stages. Never expose these worker-only columns.
        let slot = key.slot;
        let position = match partial.iter().position(|a| matches!(a, Agg::GroupKey(s) if *s == slot)) {
            Some(position) => position,
            None => {
                let Some(column) = input_layout.column(slot.0) else { return Ok(()) };
                columns.push(column.clone());
                partial.push(Agg::GroupKey(slot));
                partial.len() - 1
            }
        };
        key.slot = InputSlot(position);
    }
    let is_append = append.is_some();
    let mut scan = match (append, range) {
        (Some(scan), _) => scan,
        (_, Some((index, lower, upper))) => {
            let Some(slots) = source.scan_slots() else { return Ok(()) };
            let Some(scan) = catalog.parallel_index_range(table, index, lower, upper, &slots)? else { return Ok(()) };
            scan
        }
        _ => {
            let Some(scan) = catalog.parallel_scan(table, false, keys.is_empty(), 1)? else { return Ok(()) };
            scan
        }
    };
    let index = match source {
        Node { kind: OperatorKind::Projection { input, expressions: Projection::Expressions { items, .. } }, .. }
            if !is_append && range.is_none() && matches!(&**input, Node { kind: OperatorKind::Scan { .. }, .. })
                && keys.is_empty() && catalog.index_scans_enabled() => match items.as_slice() {
                [ProjectionItem::Forward(slot)] => catalog.parallel_aggregate_index(table, slot.0, &mut scan)?,
                _ => None,
            },
        _ => None,
    };
    let mut source = std::mem::replace(input, Box::new(Node::draft(OperatorKind::OneRow)));
    if !merge {
        if let Node { kind: OperatorKind::Sort { input, .. }, .. } = *source {
            source = input;
        }
    }
    if let (Some(index), Node { kind: OperatorKind::Projection { input, .. }, .. }) = (index, &mut *source) {
        if let Node { kind: OperatorKind::Scan { access, .. }, .. } = &mut **input {
            *access = ScanAccess::Secondary { index, key: physical_plan::IndexSearch::Tuple(physical_plan::TupleSearch {
                heap: None, bound: Vec::new(), comparison: query::Comparison::Eq, bitmap: false,
            }) };
        }
    }
    let mode = if private_hash {
        // The inner table is scanned in full by each participant. Only
        // the probe ranges are assigned to workers by this Gather.
        let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut *source else { unreachable!() };
        let Node { kind: OperatorKind::Join { outer, .. }, .. } = &mut **input else { unreachable!() };
        let Node { kind: OperatorKind::Scan { access, .. }, .. } = &mut **outer else { unreachable!() };
        let mut start = i64::MIN;
        let mut ranges = Vec::new();
        for end in scan.splits.drain(..) {
            ranges.push(start..=end);
            start = end + 1;
        }
        ranges.push(start..=i64::MAX);
        let workers = ranges.len();
        *access = ScanAccess::Table(PrimaryScan::ParallelRanges(ranges.into_boxed_slice()));
        scan.leader_end = None;
        physical_plan::GatherMode::Partitions { workers, owners: vec![] }
    } else {
        physical_plan::GatherMode::Ranges
    };
    *hashed = !keys.is_empty() && !merge;
    let local = Node::draft(OperatorKind::Aggregate {
        input: source,
        input_layout: input_layout.clone(),
        hashed: *hashed,
        keys: std::mem::replace(keys, final_keys),
        sets: vec![],
        expressions: partial,
    });
    **input = Node::draft(OperatorKind::Gather {
        mode,
        input: Box::new(local),
        splits: scan.splits,
        leader_end: if merge { None } else { scan.leader_end },
        keys: if merge { keys.clone() } else { vec![] },
    });
    *expressions = combine;
    *input_layout = RowLayout::new(columns).into();
    Ok(())
}

fn grouped_prefix<T, I>(mut node: &Node<T, I>, order: &[physical_plan::SortKey]) -> usize {
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(width),
    }, .. } = node
    {
        if order.iter().any(|key| key.slot.0 >= *width) {
            return 0;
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
        return 0;
    };
    if !sets.is_empty() { return 0; }
    order.iter().zip(keys).take_while(|(output, input)| {
        matches!(expressions.get(output.slot.0), Some(Agg::GroupKey(slot)) if *slot == input.slot)
            && input.comparison == output.comparison
            && input.descending == output.descending
            && input.nulls_first == output.nulls_first
    }).count()
}
