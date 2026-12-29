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
use super::{keys, simple, Catalog};
use query::{ColumnIdentity, Predicate, Query, RangeTableEntry, SetInput};
use sql_types::query::SetOperator;

/// A boolean output of an inner LATERAL UNION ALL can be tested by
/// each arm in its own scope. This preserves any outer-column levels
/// already bound inside the arm. Do not move tests across LIMIT, a
/// volatile target, a window or a set-returning projection.
fn lateral_filters(q: &mut Query<'_>) {
    let comma = matches!(q.sources.roots.as_slice(), [a, b]
        if matches!(q.sources.get(*a), Some(query::Source::Table(query::RelationIndex(0))))
            && matches!(q.sources.get(*b), Some(query::Source::Table(query::RelationIndex(1)))));
    if !comma
        && !matches!(q.sources.single_root(), Some(query::Source::Join {
        kind: query::JoinKind::Inner, conditions, keys, ..
    }) if keys.is_empty() && conditions.iter().all(|p| matches!(p, Predicate::Truth(Expr::Boolean(true)))))
    {
        return;
    }
    let [RangeTableEntry::Table(_), RangeTableEntry::Derived {
        query: child,
        lateral: true,
        snapshot: None,
        ..
    }] = q.relations.as_mut_slice()
    else {
        return;
    };
    if child.limit.is_some()
        || child.lock.is_some()
        || !child.common_tables.is_empty()
        || !child.order.is_empty()
    {
        return;
    }
    let Some(set) = &mut child.set else { return };
    let SetInput::Compound(branches) = &mut set.input else {
        return;
    };
    if set.operator != SetOperator::UnionAll
        || branches.is_empty()
        || branches.iter().any(|branch| {
            let arm = &branch.query;
            arm.limit.is_some()
                || arm.lock.is_some()
                || arm.grouping.is_some()
                || arm.options.distinct
                || arm.set.is_some()
                || !arm.order.is_empty()
                || !arm.having.is_empty()
                || !arm.subqueries.is_empty()
                || arm.projection.iter().any(|item| {
                    let e = &item.expression;
                    !e.is_immutable()
                        || e.contains_aggregate()
                        || e.contains_window()
                        || e.contains_set_returning_call()
                })
        })
    {
        return;
    }
    q.filter.retain(|p| {
        let Predicate::Truth(Expr::Column(ColumnRef::Column(v))) = p else {
            return true;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return true;
        };
        if v.relation.0 != 1
            || !branches.iter().all(|b| {
                b.query.projection.get(index.0).is_some_and(|t| {
                    t.expression
                        .sql_type()
                        .is_some_and(|ty| ty.oid() == sql_types::Oid::BOOL)
                })
            })
        {
            return true;
        }
        for branch in &mut *branches {
            let expr = branch.query.projection[index.0].expression.clone();
            if !matches!(expr, Expr::Boolean(true)) {
                let predicate = match expr {
                    Expr::Predicate(p) => *p,
                    e => Predicate::Truth(e),
                };
                add_filter(&mut branch.query.filter, predicate);
            }
        }
        false
    });
}

/// A predicate can move across UNION only if every branch has a safe
/// replacement. Never expose a partially translated predicate to planning.
fn push_filters(q: &mut Query<'_>) {
    if q.filter.is_empty() || !q.subqueries.is_empty() || q.lock.is_some() {
        return;
    }
    lateral_filters(q);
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
    let binary = match set.operator {
        SetOperator::Union | SetOperator::UnionAll => false,
        SetOperator::Intersect | SetOperator::IntersectAll
        | SetOperator::Except | SetOperator::ExceptAll => true,
        SetOperator::None => return,
    };
    let SetInput::Compound(branches) = &mut set.input else {
        return;
    };
    if branches.is_empty() || !branches.iter().all(|b| b.query.grouping.is_none() && safe_projection(&b.query)) {
        return;
    }
    // Selection commutes with min and truncated subtraction of row
    // multiplicities. Both inputs must compare the same uncoerced values.
    if binary && (!q.filter.iter().all(simple::restriction)
        || !child.order.is_empty() || !child.filter.is_empty()
        || !branches.iter().all(|b| simple::scan(&b.query)
            && b.query.projection.iter().all(|t| simple::integer(&t.expression))
            && b.query.filter.iter().all(simple::restriction)))
    {
        return;
    }
    q.filter.retain(|predicate| {
        if !predicate.is_immutable()
            || !(matches!(predicate, Predicate::Compare { .. } | Predicate::NullTest { .. } | Predicate::Logical { .. })
                || set.operator == SetOperator::UnionAll && matches!(predicate, Predicate::Truth(_)))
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
                    if binary && replacement.is_none_or(|item|
                        item.expression.try_return_type() != Some(&var.column_type.sql_type)) {
                        valid = false;
                    }
                    // A UNION or a distinct branch may already have discarded
                    // equal rows whose binary images differ.
                    if var.column_type.sql_type.is_composite()
                        && (set.operator != SetOperator::UnionAll || branch.query.options.distinct)
                        && !predicate.fixes_record_key(&Expr::Column(query::ColumnRef::Column(var)))
                    {
                        valid = false;
                    }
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
            add_filter(&mut branch.query.filter, pushed);
        }
        false
    });
}

// Simplify the translated predicate, not the parent expression. An OR
// can become a conjunction in only one branch. UNKNOWN is not FALSE when
// the value is still nested below another boolean operation.
fn simplify(expr: Expr) -> Expr {
    if let Some(value) = constant_value(&expr).and_then(|v| v.truth().ok()) {
        return match value {
            values::Truth::True => Expr::Boolean(true),
            values::Truth::False => Expr::Boolean(false),
            _ => expr,
        };
    }
    let Expr::Predicate(test) = expr else {
        return expr;
    };
    let Predicate::Logical { operator, operands } = *test else {
        return Expr::Predicate(test);
    };
    let identity = match operator {
        query::LogicalOperator::And => true,
        query::LogicalOperator::Or => false,
        _ => return Expr::Predicate(Box::new(Predicate::Logical { operator, operands })),
    };
    let mut kept = Vec::new();
    for operand in operands {
        match simplify(operand) {
            Expr::Boolean(b) if b == identity => {}
            Expr::Boolean(b) => return Expr::Boolean(b),
            other => kept.push(other),
        }
    }
    match kept.len() {
        0 => Expr::Boolean(identity),
        1 => kept.remove(0),
        _ => Expr::Predicate(Box::new(Predicate::Logical {
            operator,
            operands: kept,
        })),
    }
}

fn add_filter(filters: &mut Vec<Predicate>, predicate: Predicate) {
    let expr = simplify(Expr::Predicate(Box::new(predicate)));
    let predicate = match expr {
        Expr::Boolean(true) => return,
        Expr::Predicate(p) => *p,
        other => Predicate::Truth(other),
    };
    match predicate {
        Predicate::Logical {
            operator: query::LogicalOperator::And,
            operands,
        } => {
            for expr in operands {
                filters.push(match expr {
                    Expr::Predicate(p) => *p,
                    other => Predicate::Truth(other),
                });
            }
        }
        // In a WHERE clause a strict reflexive comparison discards NULL.
        Predicate::Compare {
            left,
            operator,
            right,
            ..
        } if matches!(left, Expr::Column(ColumnRef::Column(_)))
            && left == right
            && left
                .try_return_type()
                .is_some_and(|t| t.is_signed_integer())
            && crate::access::key_comparison(operator) == Some(query::Comparison::Eq) =>
        {
            filters.push(Predicate::NullTest { row_width: None,
                operand: left,
                negated: true,
            });
        }
        other => filters.push(other),
    }
}

fn safe_projection(q: &Query<'_>) -> bool {
    q.set.is_none()
        && q.limit.is_none()
        && q.lock.is_none()
        && q.options.distinct_on == 0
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

// The consumer ignores repetitions. Reject limits and grouping sets
// before removing either form of duplicate elimination.
fn omit_duplicates(input: &mut Query<'_>) {
    if !(input.options.distinct || input.grouping.is_some())
        || !input.projection.iter().all(|p| simple::integer(&p.expression))
        || (input.grouping.is_some() && !keys::only_groups(input))
    {
        return;
    }
    if safe_projection(input) {
        input.grouping = None;
        input.options.distinct = false;
    }
}

// For a plain column, ANALYZE gives a group estimate directly. Do not
// extrapolate through predicates, sampling or row-count restrictions.
fn projected_groups<C: Catalog>(
    resolver: C,
    q: &query::Query<'_>,
) -> Result<Option<f32>, C::Error> {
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
    resolver.estimated_groups(table.id, column.0)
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
            .is_some_and(|v| v != values::Truth::True)
    })
}

// INTERSECT can build on either input, including for bag intersection.
// Choose before EXPLAIN captures range names and the planner binds scans.
// The parent target list retains the original result names and types.
pub(super) fn plan<C: Catalog>(
    resolver: C,
    q: &mut query::Query<'_>,
) -> Result<(), C::Error> {
    push_filters(q);
    if matches!(q.relations.as_slice(), [RangeTableEntry::Derived { .. }])
        && q.set.is_none() && q.having.is_empty() && q.filter.is_empty()
        && q.subqueries.is_empty() && q.limit.is_none() && !q.locks_rows()
        && q.order.iter().all(|k| matches!(k.expression, Expr::Column(_) | Expr::OutputRef { .. }))
        && keys::ignores_duplicates(q)
    {
        if let [RangeTableEntry::Derived { query, lateral: false, snapshot: None, .. }] =
            q.relations.as_mut_slice()
        {
            omit_duplicates(query);
        }
    }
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
        if matches!(set.operator, SetOperator::Union | SetOperator::Intersect | SetOperator::Except) {
            omit_duplicates(&mut branch.query);
        }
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
