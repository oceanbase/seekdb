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

//! Choose worker-local DISTINCT or a bounded parallel scan.

use super::super::ParallelScan;
use super::{
    AccessMethod, Demand, IndexKey, PrimaryKeySelection, Requirements, ScanBinding, Statistics,
};
use query::{Expr, Predicate};
pub struct Gather {
    pub scan: ParallelScan,
    pub hash: bool,
    pub index_order: Vec<usize>,
}

fn simple(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }
    ) && expr.sql_type().is_some_and(|ty| ty.is_signed_integer())
}

pub(super) fn choose<C: Statistics>(
    catalog: &C,
    table: &ScanBinding<'_>,
    spec: &mut Requirements<'_, '_>,
    demand: Demand<'_>,
) -> Result<Option<Gather>, C::Error> {
    if spec.lock
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || demand.hash_distinct
        || !spec.final_outputs.is_empty()
    {
        return Ok(None);
    }
    let index = !spec.selected.input_order.is_empty()
        && spec.selected.input_order.len() == spec.projection.len()
        && demand.requested_order == 0;
    if spec.distinct {
        if !spec.filter.is_empty() || (!index && (!spec.order.is_empty() || spec.distinct_on > 0)) {
            return Ok(None);
        }
    } else if demand.limit.count != Some(1)
        || demand.limit.offset != 0
        || spec.filter.is_empty()
        || !spec.order.is_empty()
        || !spec.filter.iter().all(|p| {
            matches!(p,
            Predicate::Compare { left, right, operator, .. }
                if operator.operation().is_some() && simple(left) && simple(right))
        })
    {
        return Ok(None);
    }
    let Some(scan) = catalog.parallel_access(table, index, !spec.distinct, 1)? else {
        return Ok(None);
    };
    let mut computed = false;
    for item in spec.projection {
        let expr = &item.expression;
        if simple(expr) {
            continue;
        }
        let Expr::Call {
            sql: Some(function),
            operands,
            ..
        } = expr
        else {
            return Ok(None);
        };
        // Workers have no session services. Only a standalone, non-reporting
        // scalar body may execute there, even with an explicit SAFE marking.
        if !spec.distinct
            || !catalog.parallel_safe(function.oid)?
            || !operands.iter().all(simple)
            || !function.inline(operands).is_some_and(|e| simple(&e))
        {
            return Ok(None);
        }
        computed = true;
    }
    match &spec.selected.access {
        AccessMethod::Base(PrimaryKeySelection::Full) if !index => (),
        AccessMethod::Index {
            value: IndexKey::Tuple(key),
            ..
        } if key.heap.is_none() && !key.bitmap && key.bound.is_empty() => {
            if computed && !index {
                spec.selected.access = AccessMethod::Base(PrimaryKeySelection::Full);
            } else if !index {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(Gather {
        scan,
        hash: catalog.hash_aggregation_enabled() && !computed && !index,
        index_order: spec.selected.input_order.clone(),
    }))
}
