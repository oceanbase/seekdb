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

use query::{ColumnRef, Expr};

pub fn inexpensive_filter(predicate: &query::Predicate, barrier: bool) -> bool {
    // A direct built-in integer comparison can be used as an index
    // qualification even across a security barrier.
    if let query::Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(var)),
        right: Expr::SignedInteger { .. },
        ..
    } = predicate
    {
        return var.column_type.sql_type.is_signed_integer()
            && crate::access::key_comparison(*operator).is_some();
    }
    if let query::Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(var)),
        right:
            Expr::Call {
                function: query::Function::Cast | query::Function::CatalogCast { .. },
                operands,
                return_type,
                ..
            },
        ..
    } = predicate
    {
        return var.column_type.sql_type.is_floating()
            && return_type.is_floating()
            && matches!(operands.as_ref(), [Expr::SignedInteger { .. }])
            && crate::access::key_comparison(*operator).is_some();
    }
    let (query::Predicate::Truth(expr) | query::Predicate::Not(expr)) = predicate else {
        return false;
    };
    let Expr::Call {
        sql: Some(def),
        operands,
        ..
    } = expr
    else {
        return false;
    };
    def.cost < 1.0
        && (!barrier || def.leakproof)
        && operands
            .iter()
            .all(|arg| matches!(arg, Expr::Column(ColumnRef::Column(_))))
}

/// Push predicates from the statement's immediate view reference only.
/// Nested query blocks keep their evaluation and EXPLAIN boundaries.
pub(super) fn push_filters<C: crate::Statistics>(
    node: &mut crate::LogicalOperator<'_>,
    catalog: &C,
) -> Result<(), C::Error> {
    use crate::logical_plan::scope::Operand;
    let crate::LogicalOperator::Scope(scope) = node else {
        return Ok(());
    };
    let [
        Operand::View {
            table,
            query: child,
            ..
        },
    ] = scope.input.operands.as_mut_slice()
    else {
        return Ok(());
    };
    let predicates = &mut scope.predicates;
    if predicates.is_empty()
        || scope.input.lock.is_some()
        || child.input.lock.is_some()
        || child.limit.is_some()
        || child.group.is_some()
        || child.input.set.is_some()
        || child.output.distinct
        || child.input.operands.len() != 1
    {
        return Ok(());
    }
    let columns = &child.output.columns;
    let barrier = catalog.security_barrier(table.id)?;
    let unfiltered = child.predicates.is_empty();
    if unfiltered {
        if barrier
            || predicates.len() != 1
            || !scope.apply.is_empty()
            || !child.having.is_empty()
            || !child.order.is_empty()
            || !child.apply.is_empty()
            || !matches!(child.input.operands.as_slice(), [Operand::Scan(_)])
            || columns.iter().any(|column| {
                let expr = &column.expression;
                !expr.is_immutable()
                    || expr.contains_window()
                    || expr.contains_aggregate()
                    || expr.contains_set_returning_call()
            })
        {
            return Ok(());
        }
    } else if !columns.iter().all(|column| {
        matches!(
            column.expression,
            Expr::Column(_)
                | Expr::Subquery {
                    kind: query::SubqueryKind::Scalar,
                    ..
                }
        )
    }) {
        return Ok(());
    }
    let mut early = Vec::new();
    predicates.retain(|predicate| {
        if unfiltered {
            if !matches!(predicate, query::Predicate::Compare { .. }) || !predicate.is_immutable() {
                return true;
            }
        } else if !inexpensive_filter(predicate, barrier) {
            return true;
        }
        let mut pushed = predicate.clone();
        let mut invalid = false;
        pushed.substitute_columns(&mut |var, level| {
            let field = var
                .catalog_id()
                .and_then(|id| id.0.checked_sub(1))
                .and_then(|slot| columns.get(slot as usize))
                .filter(|entry| matches!(entry.expression, Expr::Column(_)));
            invalid |= level != 0 || var.relation.0 != 0 || field.is_none();
            Some(field?.expression.clone())
        });
        if invalid {
            return true;
        }
        early.push(pushed);
        false
    });
    child.predicates.splice(..0, early);
    Ok(())
}
