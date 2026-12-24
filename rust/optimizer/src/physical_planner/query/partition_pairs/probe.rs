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

//! A strict comparison above a LEFT JOIN rejects null-extended rows.
//! Drive the leaf lookup from the projected side, keeping computed
//! values below the join so they are evaluated in their original scope.
use super::super::lateral_join;
use super::*;
use physical_plan::{
    IndexNestedLoopJoin, IndexProbe, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem,
    ScanAccess,
};
use physical_plan::PhysicalExprKind as Kind;

pub(in super::super) enum Input {
    Single,
    Pair(usize, usize),
}

pub(in super::super) fn candidate<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    catalog: &C,
) -> Option<Input> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || a.sql_type() != b.sql_type()
        || plain_scan(left) != Some(0)
        || !on_probes.is_empty()
        || !conditions.iter().all(Predicate::is_immutable)
    {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = right.as_ref()
    else {
        return None;
    };
    let LogicalPlan::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !final_outputs.is_empty() || !columns.iter().all(|c| c.expression.is_immutable()) {
        return None;
    }
    let scan = match input.as_ref() {
        LogicalPlan::Filter { input, predicates }
            if predicates.iter().all(Predicate::is_immutable) =>
        {
            input.as_ref()
        }
        n => n,
    };
    if plain_scan(scan) == Some(0) {
        return Some(Input::Single);
    }
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = scan
    else {
        return None;
    };
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    if plain_scan(left) != Some(0)
        || plain_scan(right) != Some(1)
        || !on_probes.is_empty()
        || access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || a.sql_type() != b.sql_type()
        || !catalog.covering_scans_enabled()
    {
        return None;
    }
    let width = |n: &LogicalPlan<'_>| {
        let LogicalPlan::Scan { table, .. } = n else {
            return None;
        };
        catalog.scan_width(table)
    };
    Some(Input::Pair(width(left)?, width(right)?))
}

pub(super) fn scan<T, I>(n: &Node<T, I>) -> Option<&T> {
    match n {
        Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } => Some(table),
        _ => None,
    }
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    let (node, order) = match root {
        Node::Sort {
            input,
            keys,
            presorted: 0,
            window_order: false,
            ..
        } => (input.as_mut(), Some(keys)),
        n => (n, None),
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items: targets, .. },
    } = node
    else {
        return Ok(());
    };
    let Node::Filter {
        input: join,
        predicates,
    } = input.as_ref()
    else {
        return Ok(());
    };
    let [test] = predicates.as_slice() else {
        return Ok(());
    };
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return Ok(());
    };
    if function.comparison() != Some(query::Comparison::Eq) || !function.is_strict() {
        return Ok(());
    }
    let [x, y] = arguments.as_ref() else {
        return Ok(());
    };
    let (Some(x), Some(y)) = (x.input_slot(), y.input_slot()) else {
        return Ok(());
    };
    if (x.0 < l.len()) == (y.0 < l.len()) {
        return Ok(());
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = join.as_ref()
    else {
        return Ok(());
    };
    if condition.lateral
        || !matches!(condition.output,JoinOutput::PreserveLeft{null_width} if null_width==r.len())
    {
        return Ok(());
    }
    let Some((a, b)) = lateral_join::equality(condition, l.len()) else {
        return Ok(());
    };
    let Some(left) = scan(outer) else {
        return Ok(());
    };
    let Node::Projection {
        input: source,
        expressions,
    } = &inner.root
    else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = expressions
    else {
        return Ok(());
    };
    let Some(ProjectionItem::Forward(key)) = items.get(b.0) else {
        return Ok(());
    };
    if items.len() != r.len() {
        return Ok(());
    }
    let (source, filters) = match source.as_ref() {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        node => (node, &[][..]),
    };
    let Some(right) = scan(source) else {
        return Ok(());
    };
    let Some(id) = catalog.stored_column(right, key.0)? else {
        return Ok(());
    };
    let leaves = catalog.aligned_partitions([left, right], [l[a.0], id], i64::MIN..=i64::MAX)?;
    if leaves.is_empty() {
        return Ok(());
    }
    let width = l.len() + r.len();
    let swap = |i: usize| {
        if i < l.len() {
            Some(i + r.len())
        } else if i < width {
            Some(i - l.len())
        } else {
            None
        }
    };
    let Some(tests) = condition
        .predicates
        .iter()
        .chain(predicates)
        .map(|p| lateral_join::remap(p, &swap))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let mut children = Vec::new();
    for [(table, _), (driver, _)] in leaves {
        let (_, Some(index)) = catalog.leaf_key(&table, l[a.0])? else {
            return Ok(());
        };
        let mut node = outer_node(Inner::Table(driver));
        if !filters.is_empty() {
            node = Node::Filter {
                input: Box::new(node),
                predicates: physical_plan::ExpressionGroup::predicates(filters.to_vec()),
            };
        }
        let outer = Box::new(Node::Projection {
            input: Box::new(node),
            expressions: expressions.clone(),
        });
        let join = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer,
            outer_slot: b,
            inner: IndexProbe { table, index },
            suffix: None,
            condition: JoinCondition {
                output: JoinOutput::Matches,
                predicates: physical_plan::ExpressionGroup::predicates(tests.clone()),
                left_nulls: None,
                reuse: InnerReuse::Scan,
                lateral: false,
                parent_width: 0,
                on_probes: vec![],
            },
        });
        children.push(Node::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(
                (r.len()..width)
                    .chain(0..r.len())
                    .map(|i| ProjectionItem::Forward(InputSlot(i)))
                    .collect(),
                0,
            ),
        });
    }
    **input = Node::Append { children };
    // On surviving matches the two joined integer keys are equal.
    if let Some(keys) = order {
        let mut seen = false;
        keys.retain(|k|{
            if matches!(targets.get(k.slot.0),Some(ProjectionItem::Forward(s)) if *s==a || s.0==l.len()+b.0) && matches!(k.comparison,sql_types::query::SortComparison::Default){
                return !std::mem::replace(&mut seen,true);
            }
            true
        });
    }
    Ok(())
}
