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

pub fn order_view_filters<C: super::Catalog>(
    resolver: C,
    query: &mut query::Query<'_>,
) -> Result<(), C::Error> {
    let [query::RangeTableEntry::View {
        table,
        query: child,
    }] = &mut query.relations[..]
    else {
        return Ok(());
    };
    if query.filter.is_empty()
        || query.lock.is_some()
        || child.lock.is_some()
        || child.limit.is_some()
        || child.grouping.is_some()
        || child.set.is_some()
        || child.options.distinct
        || child.relations.len() != 1
    {
        return Ok(());
    }
    let barrier = resolver.security_barrier(table.id)?;
    let unfiltered = child.filter.is_empty();
    if unfiltered {
        // Move a comparison through a plain projection only if it cannot
        // change a row count, cross a barrier or suppress volatile effects.
        if barrier
            || query.filter.len() != 1
            || !query.subqueries.is_empty()
            || !child.having.is_empty()
            || !child.order.is_empty()
            || !child.subqueries.is_empty()
            || !matches!(
                child.relations.as_slice(),
                [query::RangeTableEntry::Table(_)]
            )
            || child.projection.iter().any(|e| {
                let expr = &e.expression;
                !expr.is_immutable()
                    || expr.contains_window()
                    || expr.contains_aggregate()
                    || expr.contains_set_returning_call()
            })
        {
            return Ok(());
        }
    } else if !child.projection.iter().all(|e| {
        matches!(
            e.expression,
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
    query.filter.retain(|predicate| {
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
                .and_then(|slot| child.projection.get(slot as usize))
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
    child.filter.splice(..0, early);
    Ok(())
}
