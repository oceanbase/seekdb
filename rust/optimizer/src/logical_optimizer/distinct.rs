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

//! Reduce DISTINCT to a single winner only after the original ordering and
//! pagination have become explicit operators.
use crate::{logical_plan, LogicalOperator, RowLimit};
use query::{Expr, Predicate, SortKey, TargetEntry};

fn fixed_keys(
    columns: &[TargetEntry<'_>],
    filters: &[Predicate],
    order: &[SortKey],
    prefix: usize,
) -> bool {
    if order.len() < prefix
        || columns.iter().any(|column| {
            column.expression.contains_set_returning_call()
                || column.expression.contains_aggregate()
        })
    {
        return false;
    }
    let fixed = |column: &Expr| {
        if matches!(
            column,
            Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Null
                | Expr::Boolean(_)
        ) {
            return true;
        }
        if !matches!(column, Expr::Column(_)) {
            return false;
        }
        if column.sql_type().is_some_and(|ty| ty.is_composite()) {
            return filters.iter().any(|p| p.fixes_record_key(column));
        }
        column.sql_type().is_some_and(|ty| ty.is_signed_integer())
            && filters.iter().any(|predicate| {
                let Predicate::Compare {
                    left,
                    operator,
                    right,
                    ..
                } = predicate
                else {
                    return false;
                };
                if operator.operation() != Some(query::Comparison::Eq) {
                    return false;
                }
                let value = if left == column {
                    right
                } else if right == column {
                    left
                } else {
                    return false;
                };
                value.sql_type().is_some_and(|ty| ty.is_signed_integer())
                    && value.is_immutable()
                    && !value.depends_on_row()
            })
    };
    if prefix == 0 {
        !columns.is_empty() && columns.iter().all(|item| fixed(&item.expression))
    } else {
        order[..prefix].iter().all(|key| match &key.expression {
            Expr::OutputRef { index, .. } => columns
                .get(index.0)
                .is_some_and(|item| fixed(&item.expression)),
            expr => fixed(expr),
        })
    }
}

fn order_filters(filters: &mut [Predicate]) {
    // Simple integer equalities supply fixed grouping keys. As in the
    // planner's equivalence-class pass, append these implied restrictions
    // after the ordinary filters. Never move a call with observable effects.
    if filters.len() > 1
        && filters.iter().all(|p| {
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
                && [left, right].iter().all(|e| {
                    matches!(
                        e,
                        Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }
                    ) && e.sql_type().is_some_and(|t| t.is_signed_integer())
                })
        })
    {
        filters.sort_by_key(|p| {
            matches!(p, Predicate::Compare { operator, .. }
            if operator.operation() == Some(query::Comparison::Eq))
        });
    }
}

/// Visit ORDER before its DISTINCT child. DISTINCT ON still needs the
/// nonconstant suffix to choose the correct winner.
pub(super) fn simplify(node: &mut LogicalOperator<'_>) {
    use LogicalOperator::*;
    let (distinct, order) = match &mut *node {
        Order { input, keys, .. } => (input.as_mut(), keys.as_slice()),
        other => (other, &[][..]),
    };
    let Distinct { input, prefix, .. } = distinct else {
        return;
    };
    let (Project { columns, input, .. } | Window { columns, input, .. }) = input.as_mut() else {
        return;
    };
    let filters = match input.as_mut() {
        Set { .. } | Values { .. } => return,
        Filter { predicates, .. } => predicates.as_mut_slice(),
        _ => &mut [],
    };
    order_filters(filters);
    if !fixed_keys(columns, filters, order, *prefix) {
        return;
    }
    let prefix = *prefix;
    let (distinct, mut keys) = match std::mem::replace(node, OneRow) {
        Order { input, keys, .. } => (*input, keys),
        other => (other, Vec::new()),
    };
    let Distinct { mut input, .. } = distinct else {
        unreachable!()
    };
    if prefix == 0 {
        keys.clear();
    } else {
        keys.drain(..prefix);
    }
    if let Project {
        columns,
        final_outputs,
        ..
    }
    | Window {
        columns,
        final_outputs,
        ..
    } = input.as_mut()
    {
        *final_outputs = logical_plan::final_outputs(columns, &keys, false);
    }
    if !keys.is_empty() {
        input = Box::new(Order { input, keys, strategy:None });
    }
    *node = Limit {
        input,
        limit: RowLimit {
            count: Some(1),
            offset: 0,
        },
    };
}

/// An explicit LIMIT/OFFSET still applies after the single winner. Keep
/// that outer page separate, including LIMIT 0 and WITH TIES.
pub(super) fn fold_limit(node: &mut LogicalOperator<'_>) {
    let LogicalOperator::Page { input, limit } = node else {
        return;
    };
    if limit.with_ties || matches!(input.as_ref(), LogicalOperator::Limit { .. }) {
        return;
    }
    if let Ok(limit) = logical_plan::row_limit(limit) {
        let LogicalOperator::Page { input, .. } = std::mem::replace(node, LogicalOperator::OneRow)
        else {
            unreachable!()
        };
        *node = LogicalOperator::Limit { input, limit };
    }
}

/// Determine the order requirement from the surviving consumer. A pushed
/// restriction no longer obscures the order of a projected DISTINCT.
pub(super) fn consumer_order(node: &mut LogicalOperator<'_>) {
    use sql_types::postgres::builtins::procedure;
    use LogicalOperator::*;
    let (input, targets) = match node {
        Filter { input, .. } => (input, None),
        Aggregate { input, columns, .. }
        | Project { input, columns, .. }
        | Window { input, columns, .. } => (input, Some(columns)),
        _ => return,
    };
    let Inline { input, .. } = input.as_mut() else {
        return;
    };
    let Distinct {
        prefix: 0,
        unordered_consumer,
        ..
    } = input.as_mut()
    else {
        return;
    };
    *unordered_consumer = targets.is_none_or(|columns| {
        !columns.is_empty()
            && columns.iter().all(|item| {
                matches!(&item.expression, Expr::OuterColumn { .. })
                    || matches!(&item.expression, Expr::Aggregate(aggregate)
                    if aggregate.filter.is_none() && aggregate.order.is_empty()
                        && aggregate.function.is_some_and(|f| f.oid == procedure::COUNT_STAR))
            })
    });
}
