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

use super::{AccessMethod, IndexKey, Requirements, ScanBinding, Statistics};
use query::{ColumnRef, Comparison, Expr, Predicate, Var};
fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

/// Return simple keys for which a change of comparison order preserves
/// both the partition and the semantics of each projected expression.
fn simple_keys(spec: &Requirements<'_, '_>) -> Option<Vec<Expr>> {
    if spec.group_keys.len() < 2
        || spec.lock
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec.having.is_empty()
        || spec
            .projection
            .iter()
            .any(|t| t.expression.contains_window())
    {
        return None;
    }
    spec.group_keys
        .iter()
        .map(|k| {
            let e = match &k.expression {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                e => e,
            };
            column(e).map(|_| e.clone())
        })
        .collect()
}

pub(super) fn indexed_path<C: Statistics>(
    source: &ScanBinding<'_>,
    catalog: &C,
    spec: &mut Requirements<'_, '_>,
) -> Result<Option<AccessMethod>, C::Error> {
    let Some(mut expressions) = simple_keys(spec) else {
        return Ok(None);
    };
    let count = expressions.len();
    let mut required = std::collections::BTreeSet::new();
    for item in spec.projection {
        item.expression.read_columns(&mut required);
        if let Expr::Aggregate(agg) = &item.expression {
            if agg.distinct {
                for arg in &agg.arguments {
                    if column(arg).is_some() && !expressions.contains(arg) {
                        expressions.push(arg.clone());
                    }
                }
            }
        }
    }
    for key in spec.order {
        key.expression.read_columns(&mut required);
    }
    let restriction = match spec.filter {
        [] => None,
        [
            Predicate::Compare {
                left,
                operator,
                right: Expr::SignedInteger { value, .. },
                ..
            },
        ] if super::access::key_comparison(*operator) == Some(Comparison::Lt)
            && column(left).is_some_and(|v| v.column_type.sql_type.is_signed_integer()) =>
        {
            Some((left, *value))
        }
        _ => return Ok(None),
    };
    let Some(ids) = expressions
        .iter()
        .map(|e| Some(column(e)?.catalog_id()?.0))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    required.extend(ids.iter().copied());
    let required = required.into_iter().collect::<Vec<_>>();
    let Some(path) = catalog.ordered_access(source, &ids, &required, false)? else {
        return Ok(None);
    };
    if path.positions.first().is_none_or(|&i| i >= count) {
        return Ok(None);
    }
    let mut key = values::TupleSearch {
        heap: path.fetch_heap.then_some(values::HeapFetch::Ordered),
        bound: Vec::new(),
        comparison: Comparison::Eq,
        bitmap: false,
    };
    if let Some((expr, value)) = restriction {
        // A multi-component path uses the tuple encoding, in which the
        // first component alone is a valid exclusive upper bound.
        if path.positions.len() < 2 || expressions[path.positions[0]] != *expr {
            return Ok(None);
        }
        key.bound.push(values::ScalarValue::bigint(value));
        key.comparison = Comparison::Lt;
        spec.selected.consume_filter = true;
    }
    spec.selected.group_path = path
        .positions
        .iter()
        .map(|&i| expressions[i].clone())
        .collect();
    // Approximate the setup cost of incremental sorting. If the entire
    // stream fits PostgreSQL's minimum full-sort batch, a partial ordering
    // alone doesn't justify reordering the groups and tracking run ends.
    if path.positions.iter().take_while(|&&p| p < count).count() < count
        && catalog
            .estimated_rows(source)?
            .is_some_and(|rows| rows <= 32.0)
    {
        spec.selected.group_path.clear();
    }
    // A leading ORDER BY on plain group columns determines the order
    // of the group comparisons. Perform the sort once, below aggregation.
    if !spec.order.is_empty() && spec.dependent_keys.is_empty() {
        let requested = spec
            .order
            .iter()
            .map(|key| {
                if key.descending || key.nulls_first || key.comparison != Default::default() {
                    return None;
                }
                let e = match &key.expression {
                    Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                    e => e,
                };
                expressions[..count].iter().position(|x| x == e)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(requested) = requested {
            let groups =
                crate::physical_planner::aggregate::group_sequence(count, requested.into_iter());
            let common = groups
                .iter()
                .zip(&path.positions)
                .take_while(|(a, b)| a == b)
                .count();
            if common < count {
                spec.selected.group_path.truncate(common);
            }
            spec.selected.group_sequence = groups;
            spec.selected.consume_order = true;
        }
    }
    Ok(Some(AccessMethod::Index {
        storage: path.index,
        value: IndexKey::Tuple(key),
    }))
}
