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

//! Translate the executor's actual tuple layout into the planner's memory budget.
use catalog_types::{Column, ColumnVisibility};
use crate::physical_planner::cost;
pub(super) use crate::physical_planner::cost::{cheap_rescan, heap_pages, index_pages_cost, prefer_unique_loop};

pub(super) fn prefer_covering(rows: f32, payload: i64, columns: &[Column], keys: &[u64], random_page_cost: f64) -> bool {
    let width = |c: &Column| i64::from(c.column_type.sql_type.oid().len_bytes());
    let mut key_bytes = 0;
    for key in keys {
        let Some(column) = columns.iter().find(|c| c.id == *key) else {
            return false;
        };
        if width(column) <= 0 {
            // No estimate for the variable-length part of this index.
            return false;
        }
        key_bytes += width(column);
    }
    let fixed: i64 = columns
        .iter()
        .filter(|c| c.visibility != ColumnVisibility::Hidden)
        .map(|c| width(c).max(0))
        .sum();
    cost::prefer_covering(rows, payload.max(fixed), key_bytes, random_page_cost)
}

// Keep the planner's work_mem estimate in tuple bytes, as for
// cost_material in PostgreSQL. Separately check the actual decoded row
// layout against the executor's share of the statement budget. At run
// time reservations enforce the latter even with stale statistics.
pub(super) fn fits_buffer(rows: f32, payload: i64, slots: usize, work_mem: usize) -> bool {
    use std::mem::size_of;
    use values::ScalarValue;

    let inline =
        size_of::<Vec<ScalarValue>>() as f64 + slots as f64 * size_of::<ScalarValue>() as f64;
    let limit = physical_plan::InnerReuse::buffer_limit(sql_function::DEFAULT_MEMORY_BUDGET_BYTES);
    let rows = f64::from(rows);
    heap_pages(rows, payload) * cost::PAGE <= work_mem as f64
        && rows * (inline + payload.max(0) as f64) <= limit as f64
}

// A prefix sort reads whole groups, including a lookahead tuple. A bounded
// heap compares all rows but keeps only OFFSET + LIMIT candidates. Estimate
// comparisons when one key has statistics and assume equal group sizes.
pub(super) fn prefer_incremental_sort<C: super::PlanCatalog>(
    input: &crate::LogicalPlan<'_>,
    key: &query::Expr,
    limit: crate::RowLimit,
    catalog: &C,
) -> Result<bool, C::Error> {
    let crate::LogicalPlan::Scan { table, .. } = input else { return Ok(true) };
    let query::Expr::Column(query::ColumnRef::Column(var)) = key else { return Ok(true) };
    let Some(id) = var.catalog_id() else { return Ok(true) };
    let Some(rows) = catalog.estimated_rows(table)? else { return Ok(true) };
    let Some(groups) = catalog.estimated_groups(table, id.0)? else { return Ok(true) };
    let rows = f64::from(rows).max(1.0);
    let run = (rows / f64::from(groups).clamp(1.0, rows)).ceil();
    let demand = limit.count.map_or(rows, |n| (limit.offset.saturating_add(n) as f64).min(rows));
    let consumed = ((demand / run).ceil() * run + 1.0).min(rows);
    let heap = (2.0 * demand).min(rows).max(2.0);
    Ok(consumed * (1.0 + run.log2()) < rows * heap.log2())
}
