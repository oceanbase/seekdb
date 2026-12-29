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

//! Page estimates for sequential scans and complete covering index walks.

pub const PAGE: f64 = 8192.0;
const CPU_OPERATOR_COST: f64 = 0.0025;
const CPU_TUPLE_COST: f64 = 0.01;
const RANDOM_PAGE: f64 = 4.0;
const LEAF_FILL: f64 = 0.9;

// PostgreSQL heap tuple header (aligned) and page item pointer.
pub fn heap_pages(rows: f64, payload: i64) -> f64 {
    (rows * (24.0 + 4.0 + payload.max(0) as f64) / PAGE).ceil()
}

// Charge a descent and each leaf, using an aligned IndexTupleData
// header plus key and the page item pointer. Both scans visit all rows.
pub fn index_pages_cost(rows: f64, key_bytes: i64) -> f64 {
    let tuple = 8.0 + 8.0 * (key_bytes as f64 / 8.0).ceil();
    RANDOM_PAGE * (1.0 + (rows * (tuple + 4.0) / (PAGE * LEAF_FILL)).ceil())
}

// A unique equality visits at most one heap row. Charge a descent,
// one index leaf and one random heap page per alternative.
pub fn prefer_bitmap_points(rows: f32, payload: i64, probes: usize) -> bool {
    let rows = f64::from(rows);
    let scan = heap_pages(rows, payload) + rows * CPU_TUPLE_COST;
    (probes as f64) * (index_pages_cost(1.0, 4) + RANDOM_PAGE) < scan
}

pub fn prefer_covering(rows: f32, payload: i64, key_bytes: i64) -> bool {
    let rows = f64::from(rows);
    heap_pages(rows, payload) > index_pages_cost(rows, key_bytes) + 0.005 * rows
}

// For a cached inner input, compare testing every row against a
// single-page btree probe returning one match. PG19 btcostestimate
// charges the binary search plus 50 operator evaluations per page.
// Excluding I/O here is conservative for a reusable in-memory scan.
pub fn cheap_rescan(rows: f32) -> bool {
    let rows = f64::from(rows);
    let probe = (50.0 + rows.max(1.0).log2().ceil()) * CPU_OPERATOR_COST + CPU_TUPLE_COST + 0.005;
    rows * (CPU_TUPLE_COST + CPU_OPERATOR_COST) <= probe
}

// PG19 cost_material, cost_rescan and the CPU terms of the join cost
// estimates. Both plans read both inputs once. A buffered loop visits all
// pairs. Hashing checks at most one matching unique entry per probe, with
// the standard half-bucket allowance for equality comparisons.
pub(super) fn unique_join_costs(
    outer: f32,
    inner: f32,
    outer_width: i64,
    inner_width: i64,
    keys: usize,
) -> (f64, f64) {
    let (outer, inner) = (f64::from(outer), f64::from(inner));
    let comparisons = keys as f64 * CPU_OPERATOR_COST;
    let scans = heap_pages(outer, outer_width)
        + heap_pages(inner, inner_width)
        + (outer + inner) * CPU_TUPLE_COST;
    let material = inner * (2.0 * CPU_OPERATOR_COST) + (outer - 1.0) * inner * CPU_OPERATOR_COST;
    let nested = scans + material + outer * inner * (CPU_TUPLE_COST + comparisons);
    let hash = scans
        + inner * (CPU_TUPLE_COST + comparisons)
        + outer * comparisons
        + outer * (CPU_TUPLE_COST + 0.5 * comparisons);
    (nested, hash)
}

// Keep the planner's work_mem estimate in tuple bytes, as for
// cost_material in PostgreSQL. Separately check the actual decoded row
// layout against the executor's share of the statement budget. At run
// time reservations enforce the latter even with stale statistics.
pub fn fits_buffer(rows: f32, payload: i64, slots: usize, work_mem: usize, limit: usize) -> bool {
    use std::mem::size_of;
    use values::ScalarValue;

    let inline =
        size_of::<Vec<ScalarValue>>() as f64 + slots as f64 * size_of::<ScalarValue>() as f64;
    let rows = f64::from(rows);
    heap_pages(rows, payload) * PAGE <= work_mem as f64
        && rows * (inline + payload.max(0) as f64) <= limit as f64
}

use catalog_types::{Column, ColumnVisibility};
pub fn prefer_covering_columns(rows: f32, payload: i64, columns: &[Column], keys: &[u64]) -> bool {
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
    prefer_covering(rows, payload.max(fixed), key_bytes)
}
