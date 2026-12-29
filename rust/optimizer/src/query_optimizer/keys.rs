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

//! Simplify grouping, distinctness and ordering using the same catalog proof.
//! A nullable UNIQUE index normally admits multiple NULLs, so a strict join
//! key alone cannot prove that a group or a sort prefix is unique.

use super::Catalog;
use query::{ColumnRef, Expr, Predicate, Query, RangeTableEntry, SortKey, TargetEntry};
use sql_types::query::SortComparison;

fn column(expr: &Expr) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    (v.relation.0 == 0).then_some(v.catalog_id()?.0)
}

fn columns(keys: &[SortKey], output: &[TargetEntry<'_>]) -> Option<Vec<u64>> {
    keys.iter()
        .map(|key| {
            if key.comparison != SortComparison::Default {
                return None;
            }
            column(match &key.expression {
                Expr::OutputRef { index, .. } => &output.get(index.0)?.expression,
                expr => expr,
            })
        })
        .collect()
}

// A top-level strict conjunct excludes NULLs from every surviving row.
// Disjunctions and comparisons with user-defined semantics prove nothing.
fn required(p: &Predicate) -> Option<u64> {
    match p {
        Predicate::NullTest { operand, negated: true, row_width: None } => column(operand),
        Predicate::Compare { left, .. } if super::simple::restriction(p) => column(left),
        _ => None,
    }
}

pub(super) fn simplify<C: Catalog>(catalog: C, q: &mut Query<'_>) -> Result<(), C::Error> {
    if !(q.options.distinct || q.grouping.is_some() || q.order.len() > 1)
        // Without ORDER BY, the duplicate/grouping operator may be
        // the only request for an ordered index path with early stop.
        || (q.limit.is_some() && q.order.is_empty())
        || q.options.distinct_on != 0
        // Preserve the planner's rejection of unprojected DISTINCT sort keys.
        || (q.options.distinct && crate::logical_optimizer::hidden_targets(&q.projection, &q.order).next().is_some())
        || q.set.is_some()
        || q.locks_rows()
        || !q.hints.items.is_empty()
        || !q.subqueries.is_empty()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || !q.having.is_empty()
    {
        return Ok(());
    }
    let [RangeTableEntry::Table(table)] = q.relations.as_slice() else {
        return Ok(());
    };
    if table.sampling.is_some()
        || table.snapshot.is_some()
        || table.index_hints.is_some()
        || table.partitions.is_some()
        || table.returning_image
        || !q
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_) | Expr::Aggregate(_)))
    {
        return Ok(());
    }
    let unique = |ids: &[u64]| -> Result<_, C::Error> {
        let key = catalog.grouping_key(table.id, table.only, ids)?;
        if key.is_some() || q.filter.is_empty() {
            return Ok(key);
        }
        let proven: Vec<_> = q.filter.iter().filter_map(required)
            .filter(|id| ids.contains(id)).collect();
        if !proven.is_empty() && catalog.strict_join_key(table.id, table.only, &proven)? {
            return Ok(Some(proven));
        }
        Ok(None)
    };
    let output: Vec<_> = q
        .projection
        .iter()
        .filter_map(|p| column(&p.expression))
        .collect();
    let plain = output.len() == q.projection.len();
    if let Some(group) = &q.grouping {
        if group.keys.is_empty()
            || group.rollup
            || !group.sets.is_empty()
            || group.explicit_direction
        {
            return Ok(());
        }
        let Some(keys) = columns(&group.keys, &q.projection) else {
            return Ok(());
        };
        // A complete grouping key appears once, including the NULL group.
        if q.options.distinct && keys.iter().all(|id| output.contains(id)) {
            q.options.distinct = false;
        }
        if !plain || columns(&q.order, &q.projection).is_none() || unique(&keys)?.is_none() {
            return Ok(());
        }
        q.grouping = None;
    }
    if !plain {
        return Ok(());
    }
    if q.options.distinct && unique(&output)?.is_some() {
        q.options.distinct = false;
    }
    // Once a prefix is unique, later keys never break ties, even for WITH TIES.
    if q.options.distinct || q.order.len() < 2 {
        return Ok(());
    }
    let Some(ids) = columns(&q.order, &q.projection) else {
        return Ok(());
    };
    if let Some(key) = unique(&ids[..ids.len() - 1])? {
        let mut last = 0;
        for part in key {
            let Some(i) = ids.iter().position(|id| *id == part) else {
                return Ok(());
            };
            last = last.max(i);
        }
        q.order.truncate(last + 1);
        q.options.requested_order = q.options.requested_order.min(q.order.len());
    }
    Ok(())
}

// A LEFT JOIN can multiply a preserved row but cannot remove one.
// A grouped key, an extremum or COUNT(DISTINCT x) ignores these copies.
pub(super) fn ignores_duplicates(q: &Query<'_>) -> bool {
    use sql_types::postgres::builtins::procedure::*;
    if q.options.distinct_on != 0 {
        return false;
    }
    let grouped = q.grouping.is_some();
    if let Some(g) = &q.grouping {
        if g.rollup
            || g.keys.is_empty()
            || !g.sets.is_empty()
            || g.explicit_direction
            || !g
                .keys
                .iter()
                .all(|k| matches!(k.expression, Expr::Column(_) | Expr::OutputRef { .. }))
        {
            return false;
        }
    }
    q.projection.iter().all(|target| match &target.expression {
        Expr::Column(ColumnRef::Column(_)) => grouped || q.options.distinct,
        Expr::Aggregate(a)
            if a.filter.is_none() && a.order.is_empty() && a.ordered_alias.is_none() =>
        {
            matches!(a.arguments.as_slice(), [arg] if super::simple::integer(arg))
                && a.function.is_some_and(|f| {
                    matches!(
                        f.oid,
                        MIN_INT2 | MIN_INT4 | MIN_INT8 | MAX_INT2 | MAX_INT4 | MAX_INT8
                    ) || (f.oid == COUNT_ANY && a.distinct)
                })
        }
        _ => false,
    }) && !q.projection.is_empty()
}

// A simple GROUP BY that exposes only its keys just removes duplicates.
// Check every key as well as every output before dropping the grouping.
pub(super) fn only_groups(q: &Query<'_>) -> bool {
    let Some(group) = &q.grouping else { return false };
    !group.rollup && group.sets.is_empty() && !group.explicit_direction
        && !group.keys.is_empty()
        && columns(&group.keys, &q.projection).is_some_and(|keys| {
            q.projection.iter().all(|p| column(&p.expression).is_some_and(|id| keys.contains(&id)))
        })
}
