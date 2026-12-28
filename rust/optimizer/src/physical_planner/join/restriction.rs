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

//! Decide which ON restrictions feed a preserved subtree before pricing
//! its scans. The parent and child must agree on the same predicates.
use crate::{LogicalOperator, access};
use query::{ColumnRef, Expr, JoinKind, Predicate};

pub(crate) fn push_filters(
    node: &LogicalOperator<'_>,
    on: &[Predicate],
    relation: usize,
    hash: bool,
) -> bool {
    matches!(node, LogicalOperator::Join { .. })
        && (hash && unused_extension(node, on)
            || !reads_prefix(node, relation) && preserved_restriction(node, on, relation))
}

/// In A LEFT JOIN (B LEFT JOIN C), a strict A=B match cannot
/// survive a post-join test for B.key IS NULL. C can neither suppress
/// B nor change whether it matches A. Its multiplicity is immaterial,
/// and all additional null tests on B or C hold on unmatched rows.
pub(crate) fn unused_extension(node: &LogicalOperator<'_>, filters: &[Predicate]) -> bool {
    use LogicalOperator::{Join, Scan};
    let Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    let Join {
        left: b,
        right: c,
        kind: JoinKind::Left,
        conditions: extra,
        on_probes: more,
        lock: None,
        ..
    } = &**right
    else {
        return false;
    };
    let (
        Scan {
            relation: a,
            lock: None,
            ..
        },
        Scan {
            relation: b,
            lock: None,
            ..
        },
        Scan {
            relation: c,
            lock: None,
            ..
        },
        [on],
        [extension],
    ) = (&**left, &**b, &**c, conditions.as_slice(), extra.as_slice())
    else {
        return false;
    };
    if !on_probes.is_empty()
        || !more.is_empty()
        || b.0 != a.0 + 1
        || c.0 != b.0 + 1
        || !extension.is_immutable()
        || !access::join_equality(extension, *c)
            .is_some_and(|(v, _)| v.relation == *b && v.column_type.sql_type.is_signed_integer())
    {
        return false;
    }
    let Some((probe, key)) = access::hash_equality(on, *b) else {
        return false;
    };
    if probe.relation != *a || !probe.column_type.sql_type.is_signed_integer() {
        return false;
    }
    let mut rejects_match = false;
    for p in filters {
        let Predicate::NullTest {
            row_width: None,
            operand: Expr::Column(query::ColumnRef::Column(v)),
            negated: false,
        } = p
        else {
            return false;
        };
        if v.relation != *b && v.relation != *c {
            return false;
        }
        rejects_match |= v.relation == *b && v.catalog_id().is_some_and(|id| id.0 == key);
    }
    rejects_match
}

/// The driver of a left-join subtree survives every match. A restriction
/// referencing that driver alone may therefore run before any extension.
fn preserved_restriction(
    mut node: &LogicalOperator<'_>,
    on: &[Predicate],
    relation: usize,
) -> bool {
    if on.is_empty()
        || !on.iter().all(|p| {
            super::hash::local_filter(p) == Some(relation)
                && super::placement::prefix_filter(p, relation + 1)
        })
    {
        return false;
    }
    while let LogicalOperator::Join {
        left,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        if !on_probes.is_empty() || !conditions.iter().all(Predicate::is_immutable) {
            return false;
        }
        node = left;
    }
    matches!(node, LogicalOperator::Scan{relation:i,lock:None,..} if i.0==relation)
}

/// A joined right operand may contain a lateral item that needs
/// relations preceding the entire subtree. Its local ON clauses do not
/// gain access to these sibling rows.
pub fn reads_prefix(node: &crate::LogicalOperator<'_>, end: usize) -> bool {
    use crate::LogicalOperator as Plan;
    use query::{ColumnRef, Expr};
    fn reads(e: &Expr, end: usize) -> bool {
        match e {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } => v.relation.0 < end,
            Expr::OuterColumn { levels: 1, .. } => true,
            _ => e.any_child(|e| reads(e, end)),
        }
    }
    fn block(n: &Plan<'_>, end: usize) -> bool {
        match n {
            Plan::Set { branches, .. } => branches.iter().any(|(branch, _)| block(branch, end)),
            Plan::Filter { input, predicates } => {
                predicates.iter().any(|p| p.any_child(|e| reads(e, end))) || block(input, end)
            }
            Plan::Project { input, columns, .. }
            | Plan::Window { input, columns, .. }
            | Plan::Aggregate { input, columns, .. } => {
                columns.iter().any(|t| reads(&t.expression, end)) || block(input, end)
            }
            Plan::Order { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Page { input, .. }
            | Plan::Distinct { input, .. } => block(input, end),
            Plan::Values { cells } => cells.iter().any(|e| reads(e, end)),
            Plan::Join {
                left,
                right,
                conditions,
                ..
            } => {
                conditions.iter().any(|p| p.any_child(|e| reads(e, end)))
                    || block(left, end)
                    || block(right, end)
            }
            _ => false,
        }
    }
    match node {
        Plan::Inline {
            lateral: true,
            input,
            ..
        } => block(input, end),
        Plan::Join { left, right, .. } => reads_prefix(left, end) || reads_prefix(right, end),
        _ => false,
    }
}

// A LEFT (B LEFT C) ON B.k = constant may restrict the preserved
// input B, but must retain every matching C and the lower ON predicate.
pub(crate) fn nested_key(node: &LogicalOperator<'_>) -> Option<(u64, i64)> {
    let LogicalOperator::Project { input, columns, .. } = node else {
        return None;
    };
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let LogicalOperator::Join {
        left: b,
        right: c,
        kind: JoinKind::Left,
        conditions: child,
        on_probes: probes,
        lock: None,
        ..
    } = &**right
    else {
        return None;
    };
    let (
        LogicalOperator::Scan { lock: None, .. },
        LogicalOperator::Scan {
            lock: None,
            relation,
            ..
        },
        LogicalOperator::Scan { lock: None, .. },
        [test],
    ) = (&**left, &**b, &**c, conditions.as_slice())
    else {
        return None;
    };
    if !on_probes.is_empty()
        || !probes.is_empty()
        || !test.is_immutable()
        || !child.iter().all(Predicate::is_immutable)
    {
        return None;
    }
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (column, value) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { value, .. })
        | (Expr::SignedInteger { value, .. }, Expr::Column(ColumnRef::Column(v)))
            if v.relation == *relation
                && v.column_type.sql_type.builtin() == Some(sql_types::Oid::INT4)
                && i32::try_from(*value).is_ok() =>
        {
            (v.catalog_id()?.0, *value)
        }
        _ => return None,
    };
    // Only use a covering path if all consumers can be supplied from
    // the key. Reject opaque references such as whole-row arguments.
    fn covered(e: &Expr, side: usize, id: u64) -> bool {
        match e {
            Expr::Column(ColumnRef::Column(v)) => {
                v.relation.0 != side || v.catalog_id().is_some_and(|c| c.0 == id)
            }
            Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. } => false,
            _ => !e.any_child(|c| !covered(c, side, id)),
        }
    }
    if !columns
        .iter()
        .all(|p| covered(&p.expression, relation.0, column))
        || !child.iter().all(|p| {
            let mut ok = true;
            p.for_each_child(|e| ok &= covered(e, relation.0, column));
            ok
        })
    {
        return None;
    }
    Some((column, value))
}
