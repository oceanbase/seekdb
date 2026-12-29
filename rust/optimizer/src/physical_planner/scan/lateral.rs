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

use crate::{LogicalOperator, Statistics};
use query::{ColumnRef, Expr, Predicate};
use super::OuterLookup;

/// A correlated arm can seek its own index before BindOuter prefixes
/// the row. Keep the original restriction to recheck every candidate.
pub(in crate::physical_planner) fn lateral_key<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<OuterLookup>, C::Error> {
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled() || table.sampling.is_some() || table.index_hints.is_some() {
        return Ok(None);
    }
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = filters
    else {
        return Ok(None);
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return Ok(None);
    }
    let (column, parameter) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), expr @ Expr::OuterColumn { .. })
        | (expr @ Expr::OuterColumn { .. }, Expr::Column(ColumnRef::Column(v))) => (v, expr),
        _ => return Ok(None),
    };
    let Some(binding) = super::super::properties::reference(parameter) else {
        return Ok(None);
    };
    let ty = &column.column_type.sql_type;
    if !ty.is_signed_integer() || parameter.sql_type().is_none_or(|p| p.oid() != ty.oid()) {
        return Ok(None);
    }
    let Some(id) = column.catalog_id() else {
        return Ok(None);
    };
    let (Some(rows), Some(groups)) = (
        catalog.estimated_rows(table)?,
        catalog.estimated_groups(table, id.0)?,
    ) else {
        return Ok(None);
    };
    // Account for index descent and a random heap fetch per expected hit.
    let pages = (rows * (28. + catalog.estimated_payload(table)? as f32) / 8192.).ceil();
    if 4. * (1. + rows / groups.max(1.)) >= pages + rows * 0.01 {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    let keys = [id.0];
    Ok(catalog
        .ordered_access(table, &keys, &keys, true)?
        .filter(|p| p.positions == [0])
        .map(|p| OuterLookup { index: p.index, parameter: binding }))
}
