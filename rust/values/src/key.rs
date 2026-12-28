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

//! Typed key values and deferred parameter positions shared by range and point lookups.

use std::ops::Bound;

#[derive(Clone, Copy)]
pub enum PrimaryKeyOperand {
    Signed(i64),
    Parameter(usize),
}

#[derive(Clone, Copy)]
pub enum PrimaryKeySelection {
    Full,
    Point(PrimaryKeyOperand),
    Range { lower: Bound<PrimaryKeyOperand>, upper: Bound<PrimaryKeyOperand> },
}

/// A component of a typed equality probe, in declared key order.
pub enum KeyArgument {
    Value(crate::ScalarValue),
    Parameter(usize),
}

#[derive(Clone, Copy)]
pub enum HeapFetch {
    Condition(usize),
    /// Each bound is an independent equality key. Union heap locators.
    BitmapPoints,
    /// The encoded bitmap key can lose information (e.g. a trigram).
    /// The adjacent Filter rechecks its source predicate in lowering order.
    BitmapRecheck { predicate: usize, points: bool },
    /// Intersect the point hits of this index with the preceding bitmap.
    BitmapIntersection,
    /// Read the matching tuple prefix from a covering index.
    CoveredPrefix,
    /// Read every tuple from a covering index in reverse key order.
    CoveredBackward,
    /// The search key contains an exact name or a half-open name range.
    /// Keep the complete regular expression as a filter.
    NamePrefix(usize),
    /// Check a non-leading tuple key before following the row locator.
    Member { position: usize, covered: bool },
    Ordered,
}

pub struct TupleSearch {
    /// Fetch the heap row for each locator, in index order unless using a bitmap.
    pub heap: Option<HeapFetch>,
    pub comparison: sql_types::postgres::Comparison,
    /// An empty prefix scans the complete index in key order.
    pub bound: Vec<crate::ScalarValue>,
    pub bitmap: bool,
}
