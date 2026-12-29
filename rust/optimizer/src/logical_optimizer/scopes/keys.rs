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
use crate::logical_plan::scope::{Operand, Scope};
use query::{ColumnRef, Expr, Predicate, SortKey, TargetEntry};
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
        Predicate::NullTest {
            operand,
            negated: true,
            row_width: None,
        } => column(operand),
        Predicate::Compare { left, .. } if super::simple::restriction(p) => column(left),
        _ => None,
    }
}

pub(super) fn simplify<C: Catalog>(catalog: C, q: &mut Scope<'_>) -> Result<(), C::Error> {
    if !(q.output.distinct || q.group.is_some() || q.order.len() > 1)
        // Without ORDER BY, the duplicate/grouping operator may be
        // the only request for an ordered index path with early stop.
        || (q.limit.is_some() && q.order.is_empty())
        || q.output.distinct_on != 0
        // Preserve the planner's rejection of unprojected DISTINCT sort keys.
        || (q.output.distinct && crate::logical_optimizer::hidden_targets(&q.output.columns, &q.order).next().is_some())
        || q.input.set.is_some()
        || q.locks_rows()
        || q.input.hinted
        || !q.apply.is_empty()
        || !q.definitions.is_empty()
        || !q.output.window_columns.is_empty()
        || !q.having.is_empty()
    {
        return Ok(());
    }
    let [Operand::Scan(table)] = q.input.operands.as_slice() else {
        return Ok(());
    };
    if table.sampling.is_some()
        || table.snapshot.is_some()
        || table.index_hints.is_some()
        || table.partitions.is_some()
        || table.returning_image
        || !q
            .output
            .columns
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_) | Expr::Aggregate(_)))
    {
        return Ok(());
    }
    let unique = |ids: &[u64]| -> Result<_, C::Error> {
        let key = catalog.grouping_key(table.id, table.only, ids)?;
        if key.is_some() || q.predicates.is_empty() {
            return Ok(key);
        }
        let proven: Vec<_> = q
            .predicates
            .iter()
            .filter_map(required)
            .filter(|id| ids.contains(id))
            .collect();
        if !proven.is_empty() && catalog.strict_join_key(table.id, table.only, &proven)? {
            return Ok(Some(proven));
        }
        Ok(None)
    };
    let output: Vec<_> = q
        .output
        .columns
        .iter()
        .filter_map(|p| column(&p.expression))
        .collect();
    let plain = output.len() == q.output.columns.len();
    if let Some(group) = &q.group {
        if group.keys.is_empty()
            || group.rollup
            || !group.sets.is_empty()
            || group.explicit_direction
        {
            return Ok(());
        }
        let Some(keys) = columns(&group.keys, &q.output.columns) else {
            return Ok(());
        };
        // A complete grouping key appears once, including the NULL group.
        if q.output.distinct && keys.iter().all(|id| output.contains(id)) {
            q.output.distinct = false;
        }
        if !plain || columns(&q.order, &q.output.columns).is_none() || unique(&keys)?.is_none() {
            return Ok(());
        }
        q.group = None;
    }
    if !plain {
        return Ok(());
    }
    if q.output.distinct && unique(&output)?.is_some() {
        q.output.distinct = false;
    }
    // Once a prefix is unique, later keys never break ties, even for WITH TIES.
    if q.output.distinct || q.order.len() < 2 {
        return Ok(());
    }
    let Some(ids) = columns(&q.order, &q.output.columns) else {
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
        q.output.requested_order = q.output.requested_order.min(q.order.len());
    }
    Ok(())
}

// A LEFT JOIN can multiply a preserved row but cannot remove one.
// A grouped key, an extremum or COUNT(DISTINCT x) ignores these copies.
pub(super) fn ignores_duplicates(q: &Scope<'_>) -> bool {
    use sql_types::postgres::builtins::procedure::*;
    if q.output.distinct_on != 0 {
        return false;
    }
    let grouped = q.group.is_some();
    if let Some(g) = &q.group {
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
    q.output
        .columns
        .iter()
        .all(|target| match &target.expression {
            Expr::Column(ColumnRef::Column(_)) => grouped || q.output.distinct,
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
        })
        && !q.output.columns.is_empty()
}
