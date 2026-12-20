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

//! Plan compound queries after binding and view expansion.
use super::{constant_value, ColumnRef, Expr};
use query::{ColumnIdentity, Predicate, Query, RangeTableEntry, SetInput};
use sql_types::query::SetOperator;

/// A predicate can move across UNION only if every branch has a safe
/// replacement. Never expose a partially translated predicate to planning.
fn push_filters(q: &mut Query<'_>) {
    if q.filter.is_empty() || !q.subqueries.is_empty() || q.lock.is_some() {
        return;
    }
    let [RangeTableEntry::Derived {
        query: child,
        lateral: false,
        snapshot: None,
        ..
    }] = q.relations.as_mut_slice()
    else {
        return;
    };
    if child.limit.is_some() || child.lock.is_some() || !child.common_tables.is_empty() {
        return;
    }
    let Some(set) = &mut child.set else { return };
    if !matches!(set.operator, SetOperator::Union | SetOperator::UnionAll) {
        return;
    }
    let SetInput::Compound(branches) = &mut set.input else {
        return;
    };
    if branches.is_empty() || !branches.iter().all(|b| safe_projection(&b.query)) {
        return;
    }
    q.filter.retain(|predicate| {
        if !predicate.is_immutable()
            || !matches!(
                predicate,
                Predicate::Compare { .. } | Predicate::NullTest { .. }
            )
        {
            return true;
        }
        let replacements = branches
            .iter()
            .map(|branch| {
                let mut pushed = predicate.clone();
                let mut valid = true;
                pushed.substitute_columns(&mut |var, level| {
                    let replacement = match var.identity {
                        ColumnIdentity::Output(slot) if level == 0 && var.relation.0 == 0 => {
                            branch.query.projection.get(slot.0)
                        }
                        _ => None,
                    };
                    valid &= replacement.is_some();
                    Some(replacement?.expression.clone())
                });
                valid.then_some(pushed)
            })
            .collect::<Option<Vec<_>>>();
        let Some(replacements) = replacements else {
            return true;
        };
        for (branch, pushed) in branches.iter_mut().zip(replacements) {
            let expr = Expr::Predicate(Box::new(pushed.clone()));
            if constant_value(&expr).and_then(|v| v.truth().ok()) != Some(scalar::Truth::True) {
                branch.query.filter.push(pushed);
            }
        }
        false
    });
}

fn safe_projection(q: &Query<'_>) -> bool {
    q.set.is_none()
        && q.limit.is_none()
        && q.lock.is_none()
        && q.options.distinct_on == 0
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.subqueries.is_empty()
        && q.common_tables.is_empty()
        && q.order.is_empty()
        && matches!(q.relations.as_slice(), [] | [RangeTableEntry::Table(_)])
        && q.projection.iter().all(|item| {
            let value = &item.expression;
            value.is_immutable()
                && !value.contains_window()
                && !value.contains_aggregate()
                && !value.contains_set_returning_call()
        })
}

// For a plain column, ANALYZE gives a group estimate directly. Do not
// extrapolate through predicates, sampling or row-count restrictions.
fn projected_groups(
    resolver: ::catalog::Resolver<'_, '_>,
    q: &query::Query<'_>,
) -> error::Result<Option<f32>> {
    let [query::RangeTableEntry::Table(table)] = q.relations.as_slice() else {
        return Ok(None);
    };
    let [target] = q.projection.as_slice() else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(var)) = &target.expression else {
        return Ok(None);
    };
    let Some(column) = var.catalog_id() else {
        return Ok(None);
    };
    if table.sampling.is_some()
        || table.partitions.is_some()
        || table.snapshot.is_some()
        || !q.filter.is_empty()
        || !q.having.is_empty()
        || q.limit.is_some()
        || q.grouping.is_some()
        || q.set.is_some()
        || q.lock.is_some()
        || !q.order.is_empty()
        || !q.common_tables.is_empty()
        || !var.column_type.sql_type.is_signed_integer()
    {
        return Ok(None);
    }
    Ok(resolver.estimated_groups(table.id, column.0)?)
}

fn empty_set_input(q: &query::Query<'_>) -> bool {
    if let Some(set) = &q.set {
        return matches!(&set.input, query::SetInput::Compound(children)
            if !children.is_empty() && children.iter().all(|b| b.execution == query::SetBranchExecution::Pruned));
    }
    // Global aggregation and empty grouping sets can still produce a row.
    if q.grouping.is_some()
        || !q.having.is_empty()
        || q.projection
            .iter()
            .any(|item| item.expression.contains_aggregate())
    {
        return false;
    }
    q.filter.iter().any(|p| {
        if !p.is_immutable() {
            return false;
        }
        let expr = Expr::Predicate(Box::new(p.clone()));
        constant_value(&expr)
            .and_then(|v| v.truth().ok())
            .is_some_and(|v| v != scalar::Truth::True)
    })
}

// INTERSECT can build on either input, including for bag intersection.
// Choose before EXPLAIN captures range names and before lowering binds scans.
// The parent target list retains the original result names and types.
pub(super) fn plan(
    resolver: ::catalog::Resolver<'_, '_>,
    q: &mut query::Query<'_>,
) -> error::Result<()> {
    push_filters(q);
    for entry in &mut q.relations {
        if let query::RangeTableEntry::Derived { query, .. } = entry {
            plan(resolver, query)?;
        }
    }
    for query in &mut q.subqueries {
        plan(resolver, query)?;
    }
    for cte in &mut q.common_tables {
        plan(resolver, &mut cte.query)?;
    }
    let Some(set) = &mut q.set else { return Ok(()) };
    let query::SetInput::Compound(branches) = &mut set.input else {
        return Ok(());
    };
    use query::SetBranchExecution::{Empty, Pruned, Read};
    for branch in branches.iter_mut() {
        plan(resolver, &mut branch.query)?;
        branch.execution = if !empty_set_input(&branch.query) {
            Read
        } else if branch.query.relations.is_empty()
            && branch.query.set.is_none()
            && matches!(set.operator, SetOperator::Union | SetOperator::UnionAll)
        {
            // No relation to prune. A one-time false result represents
            // the empty projection without evaluating any of its targets.
            Empty
        } else {
            Pruned
        };
    }
    match set.operator {
        SetOperator::Intersect | SetOperator::IntersectAll
            if branches.iter().any(|b| b.execution == Pruned) =>
        {
            for branch in branches {
                branch.execution = Pruned;
            }
            return Ok(());
        }
        SetOperator::Except | SetOperator::ExceptAll => {
            if let [left, right] = branches.as_mut_slice() {
                // An empty right side of EXCEPT DISTINCT still requires
                // grouping the left. EXCEPT ALL can pass the left through.
                if left.execution == Pruned {
                    right.execution = Pruned;
                } else if right.execution == Pruned && set.operator == SetOperator::Except {
                    right.execution = Empty;
                }
            }
        }
        _ => {}
    }
    if matches!(
        set.operator,
        SetOperator::Intersect | SetOperator::IntersectAll
    ) {
        if let [a, b] = branches.as_slice() {
            if let (Some(left), Some(right)) = (
                projected_groups(resolver, &a.query)?,
                projected_groups(resolver, &b.query)?,
            ) {
                if left > right {
                    branches.swap(0, 1);
                }
            }
        }
    }
    Ok(())
}
