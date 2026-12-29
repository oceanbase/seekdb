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

use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate};
/// A selective EXISTS probe can share one set of build keys across the
/// scan workers. Keep the candidate side as the probe: emitting a build
/// tuple from multiple workers would require global duplicate suppression.
pub struct ParallelSemi {
    pub scan: super::super::scan::ParallelScan,
    pub outer: u64,
    pub inner: u64,
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    filters: &[Predicate],
    conditions: &[Predicate],
) -> Result<Option<ParallelSemi>, C::Error> {
    let (
        LogicalOperator::Scan {
            table, lock: None, ..
        },
        LogicalOperator::Scan {
            table: build,
            lock: None,
            ..
        },
    ) = (outer, inner)
    else {
        return Ok(None);
    };
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = conditions
    else {
        return Ok(None);
    };
    if access::key_comparison(*operator)!=Some(Comparison::Eq) || filters.is_empty() ||
        !filters.iter().all(|p|matches!(p,Predicate::Compare{left:Expr::Column(_),right:Expr::SignedInteger{..},operator,..}
            if access::key_comparison(*operator).is_some() && p.is_immutable())){
        return Ok(None);
    }
    let (a, b) = match (left, right) {
        (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
            Expr::Column(ColumnRef::Column(b)),
        )
        | (
            Expr::Column(ColumnRef::Column(b)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
        ) => (a, b),
        _ => return Ok(None),
    };
    if !a.column_type.sql_type.is_signed_integer() || !b.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
        return Ok(None);
    };
    let Some(rows) = catalog.estimated_rows(table)? else {
        return Ok(None);
    };
    let width = catalog.scan_metadata(table)?.column_ids.len();
    // Grow fanout by one at each threefold increase in heap pages.
    // The catalog also applies the session worker limit and scan costs.
    let pages = (rows * (28 + 4 * width) as f32 / 8192.).ceil() as usize;
    let fanout = 1 + pages.max(1).ilog(3) as usize;
    catalog.prepare_access(table, &[])?;
    let Some(scan) = catalog.parallel_access(table, false, false, fanout)? else {
        return Ok(None);
    };
    catalog.prepare_access(build, &[])?;
    if catalog
        .parallel_access(build, false, false, fanout)?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(ParallelSemi {
        scan,
        outer: x.0,
        inner: y.0,
    }))
}
