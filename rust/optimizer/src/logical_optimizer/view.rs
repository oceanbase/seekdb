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

/// Preserve the view's security boundary and the order of any residual
/// predicates. The column IDs on the outside name catalog attributes,
/// while the inside uses the projected expressions.
pub(super) fn push_filters<C: crate::Statistics>(
    node: &mut crate::LogicalOperator<'_>,
    catalog: &C,
) -> Result<(), C::Error> {
    use crate::LogicalOperator::*;
    let Filter { input, predicates } = node else { return Ok(()) };
    let Inline { input: child, view: Some(view), .. } = input.as_mut() else {
        return Ok(());
    };
    let (child, ordered) = match child.as_mut() {
        Order { input, .. } => (input.as_mut(), true),
        child => (child, false),
    };
    let Project { input: source, columns, .. } = child else { return Ok(()) };
    let (source, probes) = match source.as_mut() {
        ScalarApply { outer, .. } => (outer.as_mut(), true),
        source => (source, false),
    };
    let unfiltered = match source {
        Filter { input, .. } if matches!(input.as_ref(), Scan { lock: None, .. } | Inline { .. }) => false,
        Scan { lock: None, .. } if !ordered && !probes => true,
        _ => return Ok(()),
    };
    let barrier = catalog.security_barrier(*view)?;
    if unfiltered {
        if barrier || predicates.len() != 1 || columns.iter().any(|column| {
            let expr = &column.expression;
            !expr.is_immutable() || expr.contains_window() || expr.contains_aggregate()
                || expr.contains_set_returning_call()
        }) {
            return Ok(());
        }
    } else if !columns.iter().all(|column| {
        matches!(column.expression, Expr::Column(_) | Expr::Subquery {
            kind: query::SubqueryKind::Scalar, ..
        })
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
    if early.is_empty() {
        return Ok(());
    }
    if let Filter { predicates, .. } = source {
        predicates.splice(..0, early);
    } else {
        *source = Filter {
            input: Box::new(std::mem::replace(source, OneRow)),
            predicates: early,
        };
    }
    if predicates.is_empty() {
        *node = std::mem::replace(input.as_mut(), OneRow);
    }
    Ok(())
}
