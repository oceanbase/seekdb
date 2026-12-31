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

//! A strict filter rejecting null-extended rows of a RIGHT join lets us
//! hash just the surviving input and group by a single equivalent key.
use physical_plan::OperatorKind;
use super::*;
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};

pub(in super::super::super) fn candidate(
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> bool {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Right,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return false;
    };
    let [Predicate::Compare {
        operator,
        left: a,
        right: b,
        ..
    }] = conditions.as_slice()
    else {
        return false;
    };
    let text = |e: &Expr| {
        matches!(e,Expr::Column(ColumnRef::Column(v)) if v.column_type.sql_type.oid()==sql_types::Oid::TEXT
        && v.column_type.sql_type.text_collation()==Some(charset::TextCollation::C))
    };
    plain_scan(left) == Some(0)
        && plain_scan(right) == Some(1)
        && on_probes.is_empty()
        && access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && text(a)
        && text(b)
        && spec.group_keys.len() == 2
        && spec.group_sets.is_empty()
        && spec.filter.len() == 1
        && spec.filter[0].is_immutable()
}

// Some(true) proves both locality and rejection. A constant can be
// part of a strict expression but alone proves no dependence on the row.
fn strict_local(e: &PhysicalExpr, width: usize) -> Option<bool> {
    match e.kind() {
        Kind::Input(i) => (i.0 < width).then_some(true),
        Kind::Constant(_) => Some(false),
        Kind::Call {
            function,
            arguments,
            ..
        } if function.is_strict() => arguments
            .iter()
            .try_fold(false, |used, e| Some(strict_local(e, width)? || used)),
        Kind::NativeCompare(_, _, a, b) => Some(strict_local(a, width)? | strict_local(b, width)?),
        _ => None,
    }
}

pub(in super::super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    plan: &mut PhysicalPlan<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    let x = l.len();
    if columns.len() != x + r.len() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Aggregate {
        input: sorted,
        keys,
        sets,
        hashed,
        expressions,
        ..
    }, .. } = &mut plan.root
    else {
        return Ok(());
    };
    if *hashed
        || !sets.is_empty()
        || !expressions
            .iter()
            .all(|e| matches!(e, AggregateExpr::GroupKey(_) | AggregateExpr::Call(_)))
    {
        return Ok(());
    }
    let [a, b] = keys.as_slice() else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Sort {
        input: projection,
        keys: order,
        presorted: 0,
        ..
    }, .. } = sorted.as_mut()
    else {
        return Ok(());
    };
    if order.len() != 2
        || !order.iter().zip(keys.iter()).all(|(s, k)| {
            s.slot == k.slot
                && !s.descending
                && !s.nulls_first
                && s.comparison == Default::default()
                && k.comparison == s.comparison
        })
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = projection.as_mut()
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Filter {
        input: join,
        predicates,
    }, .. } = input.as_ref()
    else {
        return Ok(());
    };
    let [test] = predicates.as_slice() else {
        return Ok(());
    };
    if strict_local(test, x) != Some(true) {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(right),
        condition: c,
        method: JoinMethod::Merge { keys: pairs },
    }, .. } = join.as_ref()
    else {
        return Ok(());
    };
    let [(i, j)] = pairs.as_slice() else {
        return Ok(());
    };
    let Some(left) = shape::full_scan(outer) else {
        return Ok(());
    };
    if c.lateral
        || c.parent_width != 0
        || c.output != JoinOutput::Matches
        || !c.on_probes.is_empty()
        || c.predicates.len() > 1
        || i.0 >= x
        || j.0 >= r.len()
        || !matches!(items.get(a.slot.0),Some(ProjectionItem::Forward(s)) if s==i)
        || !matches!(items.get(b.slot.0),Some(ProjectionItem::Forward(s)) if s.0==x+j.0)
    {
        return Ok(());
    }
    let Some(out) = expressions
        .iter()
        .position(|v| matches!(v,AggregateExpr::GroupKey(s) if *s==a.slot))
    else {
        return Ok(());
    };
    let leaves =
        catalog.aligned_partitions([left, right], [l[i.0], r[j.0]], i64::MIN..=i64::MAX)?;
    if leaves.is_empty() {
        return Ok(());
    }
    let children = leaves
        .into_iter()
        .map(|[(t, n), (u, m)]| Node::draft(OperatorKind::Join {
            outer: Box::new(Node::draft(OperatorKind::Filter {
                input: Box::new(outer_node(Inner::Table(t))),
                predicates: predicates.clone(),
            })),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: outer_node(Inner::Table(u)),
                output: RowLayout::new(columns[x..].to_vec()),
            })),
            method: JoinMethod::HashPairs {
                keys: vec![(*i, *j)],
                widths: (x, r.len()),
                build_left: n / 3. < m,
            },
            condition: JoinCondition {
                output: JoinOutput::Matches,
                reuse: InnerReuse::Scan,
                left_nulls: None,
                parent_width: 0,
                lateral: false,
                on_probes: vec![],
                predicates: c.predicates.clone(),
            },
        }))
        .collect();
    **input = Node::draft(OperatorKind::Append { children });
    for e in expressions {
        if matches!(e,AggregateExpr::GroupKey(s) if *s==b.slot) {
            *e = AggregateExpr::GroupKey(a.slot)
        }
    }
    keys.truncate(1);
    **sorted = std::mem::replace(&mut **projection, Node::draft(OperatorKind::OneRow));
    *hashed = true;
    let grouped = std::mem::replace(&mut plan.root, Node::draft(OperatorKind::OneRow));
    plan.root = computed::merge::sort(grouped, plan.output.columns(), InputSlot(out));
    Ok(())
}
