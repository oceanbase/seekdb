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

//! Check that an index supplies every input read above the scan.

use super::{scan_cost, AccessStrategy, PlanCatalog, ProjectionSpec, ScanTable};
use query::{ColumnRef, Expr, RelationRef};

pub(super) fn supported(expr: &Expr) -> bool {
    supported_with_probe(expr, None)
}

// An IntegerExists probe accounts for its correlation key separately.
// Never infer that an arbitrary subplan needs no columns from its parent.
pub(super) fn supported_with_probe(expr: &Expr, probe: Option<usize>) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.catalog_id().is_some(),
        Expr::Subquery { index, kind: query::SubqueryKind::Set, .. } => Some(*index) == probe,
        Expr::Column(_)
        | Expr::Subquery { .. }
        | Expr::OuterColumn { .. }
        | Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        } => false,
        _ => !expr.any_child(|child| !supported_with_probe(child, probe)),
    }
}

/// Include hidden sort keys and reject expressions with untracked inputs.
/// The selected index determines which filter columns are still needed.
pub(super) fn scan_columns(spec: &ProjectionSpec<'_>) -> Option<Vec<u64>> {
    if !spec.group_keys.is_empty() || !spec.group_sets.is_empty() || !spec.having.is_empty()
        || spec.filter.iter().any(|term| term.any_child(|expr| !supported(expr)))
    {
        return None;
    }
    let mut columns = std::collections::BTreeSet::new();
    for expr in spec.projection.iter().map(|item| &item.expression)
        .chain(spec.order.iter().map(|key| &key.expression))
    {
        if !supported(expr) { return None; }
        expr.read_columns(&mut columns);
    }
    Some(columns.into_iter().collect())
}

pub(super) fn set_input<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    source: &RelationRef<'_>,
    input: &ScanTable<C::Table>,
    catalog: &C,
) -> Result<Option<AccessStrategy<C::Index>>, C::Error> {
    if spec.projection.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
    {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(spec.projection.len());
    for item in &spec.projection {
        let Expr::Column(ColumnRef::Column(var)) = &item.expression else {
            return Ok(None);
        };
        let Some(id) = var.catalog_id() else {
            return Ok(None);
        };
        keys.push(id.0);
    }
    let mut required = keys
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    for term in &spec.filter {
        if term.any_child(|expr| !supported(expr)) {
            return Ok(None);
        }
        term.for_each_child(|expr| expr.read_columns(&mut required));
    }
    // ORDER BY can read non-output columns, including below a local LIMIT.
    for key in &spec.order {
        if !supported(&key.expression) {
            return Ok(None);
        }
        key.expression.read_columns(&mut required);
    }
    let required = required.into_iter().collect::<Vec<_>>();
    let Some(path) = catalog
        .covering_index(&input.handle, &keys, &required)?
        .filter(|path| !path.fetch_heap && path.positions.iter().copied().eq(0..keys.len()))
    else {
        return Ok(None);
    };
    let ordered = !spec.order.is_empty()
        && spec.order.len() == keys.len()
        && spec.order.iter().zip(&spec.projection).all(|(key, col)| {
            key.comparison == sql_types::query::SortComparison::Default
                && !key.descending
                && !key.nulls_first
                && key.expression == col.expression
        });
    if ordered {
        spec.input_order = path.positions;
    } else if catalog.seqscan_enabled() {
        let Some(rows) = catalog.analyzed_rows(source)? else {
            return Ok(None);
        };
        if !scan_cost::prefer_covering(
            rows,
            catalog.estimated_payload(source)?,
            &input.columns,
            &keys,
            catalog.random_page_cost(),
        ) {
            return Ok(None);
        }
    }
    let key = physical_plan::TupleSearch {
        heap: None,
        bound: Vec::new(),
        comparison: query::Comparison::Eq,
        bitmap: false,
    };
    Ok(Some(AccessStrategy::Index {
        storage: path.storage,
        value: physical_plan::IndexSearch::Tuple(key),
    }))
}
