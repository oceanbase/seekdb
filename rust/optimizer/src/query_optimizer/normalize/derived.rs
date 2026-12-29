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

//! Move restrictions below derived projections when they preserve row semantics.
use query::{ColumnIdentity, ColumnRef, Expr, Predicate, Query, RangeTableEntry, Source};

fn safe(expr: &Expr) -> bool {
    !expr.is_volatile()
        && !expr.contains_window()
        && !expr.contains_aggregate()
        && !expr.contains_set_returning_call()
        && !expr.references_outer()
}

// A type-changing cast can change the equality used by a CASE test.
fn changes_type(expr: &Expr) -> bool {
    matches!(expr, Expr::Call { function: query::Function::Cast | query::Function::AssignmentCast | query::Function::CatalogCast { .. }, operands, .. }
        if operands.first().is_some_and(|arg| arg.depends_on_row() && arg.sql_type() != expr.sql_type()))
        || expr.any_child(changes_type)
}

fn substitute(child: &Query<'_>, filter: &Predicate) -> Option<Predicate> {
    match filter {
        Predicate::Truth(e) if safe(e) => {}
        Predicate::NullTest { operand, row_width: None, .. }
            if super::super::simple::integer(operand) && child.projection.iter()
                .any(|t| matches!(t.expression, Expr::Window(_))) => {}
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } if operator.is_immutable() && safe(left) && safe(right) => {}
        _ => return None,
    }
    let mut valid = true;
    let mut replaced = false;
    let mut value = filter.clone();
    value.substitute_columns(&mut |v, level| {
        let replacement = (|| {
            let ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            if level != 0 || v.relation.0 != 0 {
                return None;
            }
            let expr = &child.projection.get(index.0)?.expression;
            // A restriction may be evaluated below the windows only if
            // it retains or removes complete partitions in every clause.
            if !safe(expr) || child.projection.iter().any(|item| {
                matches!(&item.expression, Expr::Window(w) if !w.specification.partition.contains(expr))
            }) {
                return None;
            }
            if child.options.distinct {
                let prefix = child.options.distinct_on;
                if prefix > 0 && !child.order.get(..prefix)?.iter().any(|k| match &k.expression {
                    Expr::OutputRef { index: key, .. } => *key == index,
                    e => e == expr,
                }) {
                    return None;
                }
                if !expr.sql_type().is_some_and(|ty| ty.is_composite() || ty.is_signed_integer()) {
                    return None;
                }
            }
            if expr.sql_type().is_some_and(|ty| ty.is_composite())
                && (child.options.distinct || child.grouping.is_some()
                    || child.projection.iter().any(|t| t.expression.contains_window()))
                && !filter.fixes_record_key(&Expr::Column(query::ColumnRef::Column(v)))
            {
                return None;
            }
            if let Some(group) = &child.grouping {
                if !group.keys.iter().any(|k| match &k.expression {
                    Expr::OutputRef { index: key, .. } => *key == index,
                    e => e == expr,
                }) {
                    return None;
                }
            }
            Some(expr.clone())
        })();
        valid &= replacement.is_some();
        replaced = true;
        replacement
    });
    (valid && replaced).then_some(value)
}

// Each reference to an inlined CTE has its own range index. Filter its
// input before evaluating computed fields, including ones that can fail
// on rejected rows. Only forward a direct column, never duplicate a call.
fn push_scalar_filters(q: &mut Query<'_>) {
    if !q
        .relations
        .iter()
        .any(|entry| matches!(entry, RangeTableEntry::Derived { .. }))
        || q.sources.nodes.iter().any(|(_, source)| {
            matches!(source,
            Source::Join { kind, conditions, .. }
                if *kind != query::JoinKind::Inner || !conditions.is_empty())
        })
        || !q.filter.iter().all(Predicate::is_immutable)
        || q.locks_rows()
        || q.contains_volatile_calls()
    {
        return;
    }
    q.filter.retain(|filter| {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = filter
        else {
            return true;
        };
        let (column, value) = match (left, right) {
            (Expr::Column(ColumnRef::Column(column)), value)
            | (value, Expr::Column(ColumnRef::Column(column))) => (column, value),
            _ => return true,
        };
        if !matches!(
            value,
            Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Boolean(_)
                | Expr::Literal(_)
                | Expr::Parameter(_)
        ) || operator.operation().is_none()
        {
            return true;
        }
        let ColumnIdentity::Output(index) = column.identity else {
            return true;
        };
        let Some(RangeTableEntry::Derived {
            query: child,
            lateral: false,
            joined: false,
            snapshot: None,
            hybrid_search: false,
            ..
        }) = q.relations.get_mut(column.relation.0)
        else {
            return true;
        };
        if !super::product::plain(child)
            || child.options.calc_found_rows
            || child.relations.len() != 1
            || child.projection.iter().any(|item| !safe(&item.expression))
            // Forwarding columns and row-independent values need no
            // protection against evaluating a discarded input row.
            || !child.projection.iter().any(|item| {
                item.source_relation().is_none() && item.expression.depends_on_row()
            })
        {
            return true;
        }
        let Some(target) = child.projection.get(index.0) else {
            return true;
        };
        if target.source_relation().is_none()
            || target.expression.try_return_type() != Some(&column.column_type.sql_type)
        {
            return true;
        }
        let mut pushed = filter.clone();
        pushed.substitute_columns(&mut |_, _| Some(target.expression.clone()));
        child.filter.push(pushed);
        false
    });
}

// Skipping a whole partition also skips window arguments, sort keys
// and sibling targets. An immutable expression can still raise an error.
fn safe_window_target(expr: &Expr) -> bool {
    use sql_types::postgres::builtins::procedure::*;
    let direct = |e: &Expr| matches!(e, Expr::Column(_) | Expr::SignedInteger { .. }
        | Expr::Literal(_) | Expr::Boolean(_) | Expr::Null);
    let Expr::Window(w) = expr else { return direct(expr) };
    w.alias.is_none() && w.filter.is_none() && w.frame_offsets.iter().all(Option::is_none)
        && matches!(w.function.oid, ROW_NUMBER | RANK | DENSE_RANK | COUNT_STAR | COUNT_ANY
            | MIN_INT2 | MIN_INT4 | MIN_INT8 | MAX_INT2 | MAX_INT4 | MAX_INT8
            | SUM_INT2 | SUM_INT4 | SUM_INT8)
        && w.specification.order.iter().all(|k| k.comparison == sql_types::query::SortComparison::Default)
        && !expr.any_child(|e| !direct(e))
}

pub(super) fn push_filters(q: &mut Query<'_>) {
    if q.filter.is_empty() || !q.subqueries.is_empty() || q.lock.is_some() {
        return;
    }
    push_scalar_filters(q);
    let [RangeTableEntry::Derived {
        query: child,
        lateral: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }] = q.relations.as_mut_slice()
    else {
        return;
    };
    let windowed = child
        .projection
        .iter()
        .any(|t| t.expression.contains_window());
    // A pushed partition test can skip earlier outer conjuncts.
    // Check them together before moving any of them.
    if windowed
        && (!q.filter.iter().all(super::super::simple::restriction)
            || child.grouping.is_some()
            || child.order.iter().any(|k| !matches!(k.expression, Expr::Column(_) | Expr::OutputRef { .. }))
            || !child.projection.iter().all(|t| safe_window_target(&t.expression)))
    {
        return;
    }
    if child.limit.is_some()
        || child.set.is_some()
        || (child.options.distinct
            && (windowed
                || child.grouping.is_some()
                || child.projection.iter().any(|t| !safe(&t.expression))))
        || child.lock.is_some()
        || !child.subqueries.is_empty()
        || !child.having.is_empty()
        || child
            .grouping
            .as_ref()
            .is_some_and(|g| !g.sets.is_empty() || g.keys.is_empty())
    {
        return;
    }
    if !windowed
        && !child.options.distinct
        && child.grouping.is_none()
        && (!child
            .projection
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
            || child
                .projection
                .iter()
                .any(|t| t.expression.contains_aggregate()))
    {
        return;
    }
    q.filter.retain(|filter| {
        if ((windowed || child.options.distinct) && !filter.is_immutable())
            || (child.options.distinct && filter.any_child(changes_type))
        {
            return true;
        }
        if let Some(value) = substitute(child, filter) {
            child.filter.push(value);
            false
        } else {
            true
        }
    });
    if windowed {
        prune_partitions(child);
    }
}

// A fixed partition column cannot separate rows. ORDER BY also defines
// frame endpoints, so leave even constant order expressions unchanged.
pub(super) fn prune_partitions(child: &mut Query<'_>) {
    if !child.filter.is_empty() && child.grouping.is_none() && child.set.is_none()
        && child.named_window_columns.is_empty() && child.having.is_empty()
    {
        for item in &mut child.projection {
            if let Expr::Window(window) = &mut item.expression {
                window
                    .specification
                    .partition
                    .retain(|key| !child.filter.iter().any(|p| fixes_key(p, key)));
            }
        }
    }
}

fn fixes_key(predicate: &Predicate, key: &Expr) -> bool {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = predicate
    else {
        return false;
    };
    if operator.operation() != Some(query::Comparison::Eq)
        || !operator.is_immutable()
        || !matches!(key, Expr::Column(_))
    {
        return false;
    }
    let literal = |e: &Expr| {
        matches!(
            e,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Boolean(_)
        )
    };
    let column = |e: &Expr| {
        if e == key {
            return true;
        }
        let Expr::Call {
            function: query::Function::Cast,
            operands,
            ..
        } = e
        else {
            return false;
        };
        operands.len() == 1
            && &operands[0] == key
            && e.sql_type()
                .is_some_and(|ty| key.comparison_relabel(key.sql_type().map(|t| t.oid()), ty.oid()))
    };
    column(left) && literal(right) || column(right) && literal(left)
}
