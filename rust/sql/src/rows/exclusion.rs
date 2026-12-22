// Copyright (c) 2025 OceanBase.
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

//! Refute immutable bounds only. A CHECK accepts NULL, so a contradiction
//! is useful only when the query itself requires a non-null column.
use super::{Access, Binding};
use catalog::Relation;
use query::{ColumnRef, Expr, LogicalOperator, Predicate};
use sql_types::postgres::{Comparison, Oid};

struct Range<'a> {
    column: &'a [u8],
    ty: Oid,
    low: i128,
    high: i128,
}

fn value(expr: &Expr, ty: Oid) -> Option<i128> {
    match (ty, crate::select::constant_value(expr)?) {

        (Oid::DATE | Oid::INT2 | Oid::INT4 | Oid::INT8,v)=>v.as_i64().ok().flatten().map(Into::into),
        _ => None,
    }
}

fn bounds<'a>(table: &'a Relation, predicate: &Predicate, out: &mut Vec<Range<'a>>) {
    use Comparison::*;
    let (subject, lower, upper) = match predicate {
        Predicate::Logical {
            operator: LogicalOperator::And,
            operands,
        } => {
            for term in operands {
                if let Expr::Predicate(p) = term {
                    bounds(table, p, out);
                }
            }
            return;
        }
        Predicate::Between {
            subject,
            lower,
            upper,
            negated: false,
            operators: [start, end],
            ..
        } if start.cast.is_none() && end.cast.is_none()
            && optimizer::access::key_comparison(start.operator) == Some(Ge)
            && optimizer::access::key_comparison(end.operator) == Some(Le) => (subject, Some((lower, false)), Some((upper, false))),
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } => match optimizer::access::key_comparison(*operator) {
            Some(Eq) => (left, Some((right, false)), Some((right, false))),
            Some(operation @ (Gt | Ge)) => (left, Some((right, operation == Gt)), None),
            Some(operation @ (Lt | Le)) => (left, None, Some((right, operation == Lt))),
            _ => return,
        },
        _ => return,
    };
    let Expr::Column(ColumnRef::Column(var)) = subject else {
        return;
    };
    let Some(id) = var.catalog_id() else { return };
    let Some(column) = table.codec().columns().iter().find(|col| col.id == id.0) else {
        return;
    };
    let Some(ty) = column.column_type.sql_type.builtin() else {
        return;
    };
    let mut range = Range {
        column: &column.name,
        ty,
        low: i128::MIN,
        high: i128::MAX,
    };
    if let Some((expr, strict)) = lower {
        let Some(n) = value(expr, ty) else { return };
        range.low = n + i128::from(strict);
    }
    if let Some((expr, strict)) = upper {
        let Some(n) = value(expr, ty) else { return };
        range.high = n - i128::from(strict);
    }
    out.push(range);
}

pub(super) fn restrict(
    access: &Access<'_>,
    binding: &mut Binding,
    filters: &[Predicate],
) -> error::Result<()> {
    let mode = access
        .settings
        .and_then(|(_, settings)| settings.get(variables::Key::ConstraintExclusion));
    let mode = match mode {
        Some(variables::Value::Text(text)) => text.as_ref(),
        _ => "partition",
    };
    if mode == "off" || (mode != "on" && !binding.table.has_descendants()) {
        return Ok(());
    }
    let mut ranges = Vec::new();
    for predicate in filters {
        bounds(&binding.table, predicate, &mut ranges);
    }
    if ranges.is_empty() {
        return Ok(());
    }
    let resolver = access.resolver()?;
    let mut selected = Vec::new();
    for (i, table) in binding.leaves() {
        if i == 0 && mode != "on" {
            selected.push(i);
            continue;
        }
        let mut constraints = Vec::new();
        for expr in resolver.validated_checks(table.oid())? {
            if let Expr::Predicate(check) = expr {
                bounds(table, &check, &mut constraints);
            }
        }
        let excluded = constraints.iter().any(|check| {
            ranges.iter().any(|filter| {
                check.ty == filter.ty
                    && check.column == filter.column
                    && (check.high < filter.low || check.low > filter.high)
            })
        });
        if !excluded {
            selected.push(i);
        }
    }
    binding.selected = Some(selected);
    Ok(())
}
