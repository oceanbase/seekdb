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

//! A filter on grouped or expanded output can move below the projection
//! only when it depends on scalar grouping keys or ordinary scalar outputs.
use crate::LogicalOperator;
use query::{ColumnIdentity, Expr, Predicate, SortKey, TargetEntry};

struct Output<'a, 'sql> {
    projection: &'a [TargetEntry<'sql>],
    grouping: Option<&'a [SortKey]>,
    distinct: Option<usize>,
    order: &'a [SortKey],
}

fn contains_subquery(expr: &Expr) -> bool {
    matches!(expr, Expr::Subquery { .. }) || expr.any_child(contains_subquery)
}

fn safe(expr: &Expr) -> bool {
    !matches!(expr, Expr::Subquery { .. })
        && !expr.any_child(contains_subquery)
        && !expr.is_volatile()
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

fn substitute(child: &Output<'_, '_>, filter: &Predicate) -> Option<Predicate> {
    match filter {
        Predicate::Truth(e) if safe(e) => {}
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
            if let Some(prefix) = child.distinct {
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
                && (child.distinct.is_some() || child.grouping.is_some()
                    || child.projection.iter().any(|t| t.expression.contains_window()))
                && !filter.fixes_record_key(&Expr::Column(query::ColumnRef::Column(v)))
            {
                return None;
            }
            if let Some(group) = &child.grouping {
                if !group.iter().any(|k| match &k.expression {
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

/// Move only terms that translate to complete groups or window partitions.
/// The original filter retains aggregate results and all other residuals.
pub(super) fn push_filters(node: &mut LogicalOperator<'_>) {
    use LogicalOperator::*;
    let Filter { input, predicates } = node else {
        return;
    };
    let Inline {
        input: child,
        view: None,
        lateral: false,
        common_table: false,
        ..
    } = input.as_mut()
    else {
        return;
    };

    let (child, order): (_, &[SortKey]) = match child.as_mut() {
        Order { input, keys, .. } => (input.as_mut(), keys),
        other => (other, &[]),
    };
    let (child, distinct) = match child {
        Distinct { input, prefix, .. } => (input.as_mut(), Some(*prefix)),
        other => (other, None),
    };
    let (source, columns, grouping, windowed) = match child {
        Aggregate {
            input,
            columns,
            keys,
            sets,
            having,
            ..
        } if distinct.is_none()
            && !keys.is_empty()
            && sets.is_empty()
            && having.is_empty()
            && !columns.iter().any(|item| item.expression.contains_window()) =>
        {
            (input, columns, Some(keys.as_slice()), false)
        }
        Window { input, columns, .. }
            if distinct.is_none()
                && !order.iter().any(|key| key.expression.contains_window())
                && columns.iter().all(|item| {
                    let e = &item.expression;
                    !e.is_volatile()
                        && !e.contains_set_returning_call()
                        && (!e.contains_window() || matches!(e, Expr::Window(_)))
                }) =>
        {
            (input, columns, None, true)
        }
        Project { input, columns, .. }
            if (distinct.is_some() && columns.iter().all(|item| safe(&item.expression)))
                || (distinct.is_none()
                    && columns
                        .iter()
                        .any(|item| item.expression.contains_set_returning_call())) =>
        {
            (input, columns, None, false)
        }
        // In particular never cross LIMIT, WITH TIES, set operations or HAVING.
        _ => return,
    };
    let base = match source.as_ref() {
        Filter { input, .. } => input.as_ref(),
        base => base,
    };
    if matches!(
        base,
        Scan { lock: Some(_), .. }
            | Join { lock: Some(_), .. }
            | Set { .. }
            | ScalarApply { .. }
            | SubqueryFilter { .. }
    ) {
        return;
    }

    let output = Output {
        projection: columns,
        grouping,
        distinct,
        order,
    };
    let mut pushed = Vec::new();
    predicates.retain(|filter| {
        if ((windowed || distinct.is_some()) && !filter.is_immutable())
            || (distinct.is_some() && filter.any_child(changes_type))
        {
            return true;
        }
        if let Some(value) = substitute(&output, filter) {
            pushed.push(value);
            false
        } else {
            true
        }
    });
    if pushed.is_empty() {
        return;
    }
    let filters = match source.as_mut() {
        Filter { predicates, .. } => {
            predicates.extend(pushed);
            predicates
        }
        _ => {
            let old = std::mem::replace(source.as_mut(), OneRow);
            **source = Filter {
                input: Box::new(old),
                predicates: pushed,
            };
            let Filter { predicates, .. } = source.as_mut() else {
                unreachable!()
            };
            predicates
        }
    };
    if windowed {
        for item in columns {
            if let Expr::Window(window) = &mut item.expression {
                // Keep ORDER BY for RANGE offsets even when its value is fixed.
                window
                    .specification
                    .partition
                    .retain(|key| !filters.iter().any(|p| fixes_key(p, key)));
            }
        }
    }
    if predicates.is_empty() {
        *node = std::mem::replace(input.as_mut(), OneRow);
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
