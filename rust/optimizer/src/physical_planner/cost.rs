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

//! Relative read costs in sequential row units, not elapsed time.
//! ANALYZE supplies table cardinality. Without column histograms the
//! selectivities and random-read penalties below are heuristics.

use crate::access::{IndexColumn, Rank};

/// Inputs to one scan estimate. Width bounds a primary key range.
pub struct ScanEstimate<'a> {
    pub rank: Rank,
    pub rows: f64,
    pub width: Option<u64>,
    pub column: Option<&'a IndexColumn>,
    pub covering: bool,
    /// Rows entering an explicit sort. None means there is no sort charge.
    pub sort_rows: Option<f64>,
    /// Maximum entries read by an ordered lookup with no residual conditions.
    pub row_goal: Option<u64>,
}

pub fn scan(estimate: ScanEstimate<'_>) -> f64 {
    let ScanEstimate {
        rank: path,
        rows,
        width,
        ..
    } = estimate;
    let n = rows.max(1.0);
    // A covering point still reads the secondary entry, but skips the base
    // row. Keep the same startup and cardinality for both lookup layouts.
    let point_cost = if estimate.covering { 2.0 } else { 3.0 };
    let (hits, startup, per_row) = match path {
        Rank::FullScan => (n, 0.0, 1.0),
        // The number of distinct integer primary keys caps the scan.
        Rank::BoundedPrimary => ((n / 4.0).max(1.0), 1.0, 1.0),
        Rank::OpenPrimary => ((n / 3.0).max(1.0), 1.0, 1.0),
        Rank::UniqueEquality => (1.0, 2.0, point_cost),
        // Approximate distinct values by sqrt(n) until column stats exist.
        Rank::Equality => (n.sqrt(), 2.0, point_cost),
        Rank::IndexRange => ((n / 3.0).max(1.0), 2.0, 3.0),
    };
    let rows = width.map_or(hits, |w| hits.min(w as f64));
    let rows = estimate.row_goal.map_or(rows, |goal| rows.min(goal as f64));
    // Relative comparison work, in units of one sequential row read.
    let sort = estimate.sort_rows.map_or(0.0, |n| 0.25 * n * n.max(1.0).log2());
    startup + per_row * rows + sort
}

/// Estimated rows before and after one join step. The same estimates are
/// used by subset search and by the planner for the selected input order.
#[derive(Clone, Copy)]
pub struct ProbeRows {
    pub outer: f64,
    pub inner: f64,
    pub output: f64,
}

/// Primary points bypass enumeration. Equal scores use declaration order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProbeKind {
    Index(Rank),
    Lookup,
    NestedLoop,
}

pub type ProbeCost = fn(ProbeKind, Option<ProbeRows>) -> f64;

pub fn probe(kind: ProbeKind, rows: Option<ProbeRows>) -> f64 {
    use ProbeKind::*;
    // Equal scores retain the deterministic preference for an index, then lookup.
    let Some(ProbeRows { outer, inner, output }) = rows else {
        return 0.;
    };
    output
        + match kind {
            Index(_) => outer,
            Lookup => outer + inner,
            NestedLoop => outer * inner,
        }
}

#[test]
fn cardinality_and_primary_width_change_the_winner() {
    use Rank::*;
    let cost = |rank, rows, width| {
        scan(ScanEstimate {
            rank,
            rows,
            width,
            column: None,
            covering: false,
            sort_rows: None,
            row_goal: None,
        })
    };
    assert!(cost(FullScan, 6., None) < cost(Equality, 6., None));
    assert!(cost(FullScan, 1000., None) > cost(Equality, 1000., None));
    assert!(cost(BoundedPrimary, 1000., Some(2)) < cost(UniqueEquality, 1000., None));
    assert!(cost(BoundedPrimary, 1000., Some(600)) > cost(Equality, 1000., None));
}
