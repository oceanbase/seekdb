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

use super::{
    AccessMethod, IndexKey, Requirements, ScanBinding, ScanMetadata, Statistics, scan_cost,
};
use query::{ColumnRef, Expr};

pub fn supported(expr: &Expr) -> bool {
    supported_with_probe(expr, None)
}

// An IntegerExists probe accounts for its correlation key separately.
// Never infer that an arbitrary subplan needs no columns from its parent.
pub fn supported_with_probe(expr: &Expr, probe: Option<usize>) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.catalog_id().is_some(),
        Expr::Subquery {
            index,
            kind: query::SubqueryKind::Set,
            ..
        } => Some(*index) == probe,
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

pub(super) fn set_input<C: Statistics>(
    spec: &mut Requirements<'_, '_>,
    source: &ScanBinding<'_>,
    input: &ScanMetadata<'_>,
    catalog: &C,
) -> Result<Option<AccessMethod>, C::Error> {
    if spec.projection.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
    {
        return Ok(None);
    }
    let mut keys = Vec::with_capacity(spec.projection.len());
    for item in spec.projection {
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
    for term in spec.filter {
        if term.any_child(|expr| !supported(expr)) {
            return Ok(None);
        }
        term.for_each_child(|expr| expr.read_columns(&mut required));
    }
    // ORDER BY can read non-output columns, including below a local LIMIT.
    for key in spec.order {
        if !supported(&key.expression) {
            return Ok(None);
        }
        key.expression.read_columns(&mut required);
    }
    let required = required.into_iter().collect::<Vec<_>>();
    let Some(path) = catalog
        .ordered_access(source, &keys, &required, true)?
        .filter(|path| !path.fetch_heap && path.positions.iter().copied().eq(0..keys.len()))
    else {
        return Ok(None);
    };
    let ordered = !spec.order.is_empty()
        && spec.order.len() == keys.len()
        && spec.order.iter().zip(spec.projection).all(|(key, col)| {
            key.comparison == sql_types::query::SortComparison::Default
                && !key.descending
                && !key.nulls_first
                && key.expression == col.expression
        });
    if ordered {
        spec.selected.input_order = path.positions;
    } else if catalog.seqscan_enabled() {
        let Some(rows) = catalog.analyzed_rows(source)? else {
            return Ok(None);
        };
        if !scan_cost::prefer_covering_columns(
            rows,
            catalog.estimated_payload(source)?,
            input.columns,
            &keys,
        ) {
            return Ok(None);
        }
    }
    let key = values::TupleSearch {
        heap: None,
        bound: Vec::new(),
        comparison: query::Comparison::Eq,
        bitmap: false,
    };
    Ok(Some(AccessMethod::Index {
        storage: path.index,
        value: IndexKey::Tuple(key),
    }))
}

pub(in crate::physical_planner) fn key<C: Statistics>(
    catalog: &mut C,
    source: &crate::LogicalOperator<'_>,
    key: u64,
) -> Result<Option<sql_types::Oid>, C::Error> {
    let crate::LogicalOperator::Scan { table, .. } = source else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .ordered_access(table, &[key], &[key], true)?
        .filter(|index| !index.fetch_heap && index.positions == [0])
        .map(|index| index.index))
}
