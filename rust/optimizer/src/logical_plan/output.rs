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

//! Logical result identities, evaluation requirements and constant row bounds.

use crate::{RowLimit, Unsupported};
use query::Expr;

/// An alias or ordinal names a specific output, even for a volatile call.
/// Independently written expressions must not share session reads or writes.
pub fn key_output(columns: &[query::TargetEntry<'_>], expression: &Expr) -> Option<usize> {
    match expression {
        Expr::OutputRef { index, .. } => (index.0 < columns.len()).then_some(index.0),
        _ if expression.is_immutable() => columns
            .iter()
            .position(|column| column.expression == *expression),
        _ => None,
    }
}

/// Mark whole expression trees for the final projection. Unordered LIMIT is
/// already demand driven. Group and DISTINCT inputs stay before their consumer.
pub(crate) fn final_outputs(
    columns: &[query::TargetEntry<'_>],
    order: &[query::SortKey],
    distinct: bool,
) -> Vec<usize> {
    if distinct {
        return Vec::new();
    }
    let mut required = vec![false; columns.len()];
    let mut blocking = !order.is_empty();
    let mut require = |key: &Expr| {
        if let Some(index) = key_output(columns, key) {
            required[index] = true;
        }
    };
    for key in order {
        require(&key.expression);
    }
    for column in columns {
        if let Expr::Window(window) = &column.expression {
            blocking = true;
            for key in &window.specification.partition {
                require(key);
            }
            for key in &window.specification.order {
                require(&key.expression);
            }
        }
    }
    if !blocking {
        return Vec::new();
    }
    // A scalar probe belongs to this input row. Materializing it in a
    // sort key slot bypasses the short circuit in CASE and COALESCE.
    fn contains_probe(value: &Expr) -> bool {
        matches!(value, Expr::Subquery { .. }) || value.any_child(contains_probe)
    }
    columns
        .iter()
        .enumerate()
        .filter_map(|(index, column)| {
            (!required[index]
                && !matches!(column.expression, Expr::Window(_) | Expr::Column(_))
                && !contains_probe(&column.expression))
            .then_some(index)
        })
        .collect()
}

pub(crate) fn row_limit(limit: &query::Limit) -> Result<RowLimit, Unsupported> {
    let integer = |value: &query::LimitValue| match value.expression {
        Expr::SignedInteger { value, .. } => u64::try_from(value).map_err(|_| Unsupported),
        Expr::UnsignedInteger { value, .. } => Ok(value),
        _ => Err(Unsupported),
    };
    Ok(RowLimit {
        count: limit.count.as_ref().map(integer).transpose()?,
        offset: limit
            .offset
            .as_ref()
            .map(integer)
            .transpose()?
            .unwrap_or_default(),
    })
}

pub(crate) fn needs_row(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Column(_) | Expr::Aggregate(_) | Expr::Window(_) | Expr::Subquery { .. }
    ) || expr.any_child(needs_row)
}

/// PREPARE describes the statement before dead branches are discarded.
/// A removed parameter must keep its type even if no evaluator will read it.
pub(super) fn parameters(
    query: &query::BoundQuery<'_>,
) -> std::collections::BTreeMap<usize, sql_types::SqlType> {
    use std::collections::BTreeMap;
    fn collect(expr: &Expr, types: &mut BTreeMap<usize, sql_types::SqlType>) {
        if let Expr::Parameter(query::BoundParameter::Prepare {
            index,
            sql_type: Some(declaration),
        }) = expr
        {
            types.entry(*index).or_insert_with(|| declaration.clone());
        }
        expr.for_each_child(|child| collect(child, types));
    }
    let mut types = BTreeMap::new();
    query.visit_expressions(&mut |expr| collect(expr, &mut types));
    types
}
