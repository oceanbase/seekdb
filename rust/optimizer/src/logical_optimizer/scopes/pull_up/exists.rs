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
use crate::logical_plan::scope::{Operand, Scope};
use query::{ColumnRef, Expr, Predicate};

fn plain_scan(q: &Scope<'_>) -> bool {
    matches!(q.input.operands.as_slice(),[Operand::Scan(r)] if r.sampling.is_none() && r.snapshot.is_none())
        && q.group.is_none()
        && q.having.is_empty()
        && q.input.set.is_none()
        && q.order.is_empty()
        && q.limit.is_none()
        && q.input.lock.is_none()
        && q.definitions.is_empty()
        && q.output.columns.iter().all(|c| {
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

pub(super) fn lift(q: &mut Scope<'_>) {
    let mut lifted = Vec::new();
    for p in &q.predicates {
        let Predicate::Exists {
            query: Expr::Subquery { index, .. },
            negated: false,
        } = p
        else {
            continue;
        };
        let Some(scan) = q.apply.get_mut(*index) else {
            continue;
        };
        if !plain_scan(scan) {
            continue;
        }
        let [probe] = scan.apply.as_slice() else {
            continue;
        };
        if !plain_scan(probe)
            || !probe.apply.is_empty()
            || !probe.predicates.iter().all(local_test)
        {
            continue;
        }
        // A reference to the skipped level cannot be rebound. Projections
        // and other expressions allowed above contain no outer references.
        if probe
            .predicates
            .iter()
            .any(|p| p.any_child(|e| matches!(e, Expr::OuterColumn { levels: 1, .. })))
        {
            continue;
        }
        let Some(i) = scan.predicates.iter().position(|p| {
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
            .predicates
            .iter()
            .enumerate()
            .any(|(j, p)| i != j && !local_test(p))
        {
            continue;
        }
        let mut probe = scan.apply.remove(0);
        for predicate in &mut probe.predicates {
            predicate.substitute_columns(&mut |var, level| {
                (level > 1).then(|| Expr::OuterColumn {
                    value: ColumnRef::Column(var),
                    levels: level - 1,
                })
            });
        }
        let predicate = scan.predicates.remove(i);
        lifted.push((predicate, probe));
    }
    for (mut predicate, probe) in lifted {
        if let Predicate::Exists {
            query: Expr::Subquery { index, .. },
            ..
        } = &mut predicate
        {
            *index = q.apply.len();
            q.apply.push(probe);
            q.predicates.push(predicate);
        }
    }
}
