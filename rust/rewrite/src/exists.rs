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

//! An EXISTS conjunct that does not reference the immediately enclosing
//! scan is constant for the duration of that scan. Move it to the parent
//! of a positive EXISTS so both lookups can reuse their own key sets.
use query::{ColumnRef, Expr, Predicate, Query, RangeTableEntry};

fn plain_scan(q: &Query<'_>) -> bool {
    matches!(q.relations.as_slice(),[RangeTableEntry::Table(r)] if r.sampling.is_none() && r.snapshot.is_none())
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.set.is_none()
        && q.order.is_empty()
        && q.limit.is_none()
        && q.lock.is_none()
        && q.common_tables.is_empty()
        && q.projection.iter().all(|c| {
            matches!(
                c.expression,
                Expr::Column(_) | Expr::SignedInteger { .. } | Expr::Null
            )
        })
}

fn local_test(p: &Predicate) -> bool {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return false;
    };
    operator.operation().is_some()
        && operator.is_immutable()
        && [left, right].iter().all(|e| {
            matches!(
                e,
                Expr::Column(ColumnRef::Column(_))
                    | Expr::OuterColumn {
                        value: ColumnRef::Column(_),
                        ..
                    }
                    | Expr::SignedInteger { .. }
            ) && e.try_return_type().is_some_and(|t| t.is_signed_integer())
        })
}

pub(super) fn lift(q: &mut Query<'_>) {
    let mut lifted = Vec::new();
    for p in &q.filter {
        let Predicate::Exists {
            query: Expr::Subquery { index, .. },
            negated: false,
        } = p
        else {
            continue;
        };
        let Some(scan) = q.subqueries.get_mut(*index) else {
            continue;
        };
        if !plain_scan(scan) {
            continue;
        }
        let [probe] = scan.subqueries.as_slice() else {
            continue;
        };
        if !plain_scan(probe)
            || !probe.subqueries.is_empty()
            || !probe.filter.iter().all(local_test)
        {
            continue;
        }
        // A reference to the skipped level cannot be rebound. Projections
        // and other expressions allowed above contain no outer references.
        if probe
            .filter
            .iter()
            .any(|p| p.any_child(|e| matches!(e, Expr::OuterColumn { levels: 1, .. })))
        {
            continue;
        }
        let Some(i) = scan.filter.iter().position(|p| {
            matches!(
                p,
                Predicate::Exists {
                    query: Expr::Subquery { index: 0, .. },
                    ..
                }
            )
        }) else {
            continue;
        };
        if scan
            .filter
            .iter()
            .enumerate()
            .any(|(j, p)| i != j && !local_test(p))
        {
            continue;
        }
        let mut probe = scan.subqueries.remove(0);
        for predicate in &mut probe.filter {
            predicate.substitute_columns(&mut |var, level| {
                (level > 1).then(|| Expr::OuterColumn {
                    value: ColumnRef::Column(var),
                    levels: level - 1,
                })
            });
        }
        let predicate = scan.filter.remove(i);
        lifted.push((predicate, probe));
    }
    for (mut predicate, probe) in lifted {
        if let Predicate::Exists {
            query: Expr::Subquery { index, .. },
            ..
        } = &mut predicate
        {
            *index = q.subqueries.len();
            q.subqueries.push(probe);
            q.filter.push(predicate);
        }
    }
}
