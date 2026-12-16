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

use scalar::{InputSlot, PhysicalExpr, RowLayout};
use std::ops::RangeInclusive;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub enum PrimaryKeyOperand {
    Signed(i64),
    Parameter(usize),
}

#[derive(Clone, Copy)]
pub enum PrimaryKeySelection {
    Full,
    Point(PrimaryKeyOperand),
    Range { lower: PrimaryKeyOperand, upper: PrimaryKeyOperand },
}

/// Search a ready HNSW L2 index on the statement snapshot.
pub struct AnnSearch {
    pub index_id: catalog_types::Oid,
    pub index_version: std::num::NonZeroU64,
    pub output_column: u64,
    pub index_name: Vec<u8>,
    pub vector: Box<[f32]>,
    pub ef_search: Option<u32>,
    pub count: u64,
}

pub struct FulltextSearch {
    pub index_id: catalog_types::Oid,
    pub index_version: std::num::NonZeroU64,
    pub index_name: Vec<u8>,
    pub output_column: u64,
    pub search: Box<[u8]>,
}

pub enum IndexSearch {
    Point(scalar::Value),
    SignedRange { lower: i64, upper: i64 },
}

pub enum ScanAccess<I> {
    Table(PrimaryScan),
    Secondary { index: I, key: IndexSearch },
    Ann(AnnSearch),
    Fulltext(FulltextSearch),
}

/// Each range is assigned to one worker. The planner supplies disjoint
/// ranges for the full signed primary-key space when parallel scan is enabled.
pub enum PrimaryScan {
    Serial(PrimaryKeySelection),
    ParallelRanges(Box<[RangeInclusive<i64>]>),
}

#[derive(Clone, Copy, Debug)]
pub struct SortKey {
    pub slot: InputSlot,
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Debug)]
pub enum AggregateExpr {
    GroupKey(InputSlot),
    CountAll,
    Extremum { slot: InputSlot, maximum: bool },
    ArrayAgg { slot: InputSlot, element: sql_types::postgres::Builtin },
    StringAgg { slot: InputSlot, delimiter: InputSlot },
    Count(InputSlot),
    Sum { slot: InputSlot, ty: scalar::DecimalType },
}

/// The inner child of an index nested loop is a correlated scan. Its key
/// comes from the outer row, and each secondary match is read from the heap.
pub struct IndexProbe<T, I> {
    pub table: T,
    pub index: I,
}

pub struct JoinCondition {
    /// A derived right input must be evaluated for each left row.
    pub lateral: bool,
    /// Enclosing query columns precede the two local inputs only in ON predicates.
    pub parent_width: usize,
    /// Direct signed equality slots for a bounded lookup on an unindexed table.
    pub lookup: Option<(Vec<InputSlot>, InputSlot)>,
    pub predicates: Vec<Arc<PhysicalExpr>>,
    /// Number of NULLs to append when a left join finds no matching row.
    pub null_width: Option<usize>,
}

pub struct IndexNestedLoopJoin<T, I> {
    pub condition: JoinCondition,
    pub outer: Box<PhysicalNode<T, I>>,
    pub inner: IndexProbe<T, I>,
    pub outer_slot: InputSlot,
}

pub enum Projection {
    Expressions { expressions: Vec<Arc<PhysicalExpr>>, memo_slots: usize },
    /// Keep the leading output columns, discarding hidden sort keys.
    Prefix,
}

pub struct PhysicalPlan<T, I> {
    pub root: PhysicalNode<T, I>,
    pub output: RowLayout,
}

/// The inner WHERE filters rows before the quantified comparison runs.
pub enum SubqueryTest {
    Exists {
        negated: bool,
        /// A single correlated equality can reuse the same inner key set as IN.
        membership: Option<(InputSlot, InputSlot)>,
    },
    Quantified {
        comparison: Arc<PhysicalExpr>,
        any: bool,
        /// Direct integer inputs for an independent equality membership test.
        membership: Option<(InputSlot, InputSlot)>,
    },
}

/// A base scan can be reopened (and probed) directly. An independent
/// subplan produces rows that a nested loop may need to revisit.
pub enum Inner<T, I> {
    Table(T),
    Query(Box<PhysicalPlan<T, I>>),
}

pub enum ProbeKind {
    Scalar,
    Array,
    Exists,
    /// EXISTS over a single table with one direct correlated equality.
    IntegerExists { outer: InputSlot, inner: InputSlot },
    /// The first row of an unordered integer equality scan, including NULL.
    FirstInteger { key: Arc<PhysicalExpr>, inner: InputSlot, output: InputSlot },
}

pub struct ScalarProbe<T, I> {
    pub input: PhysicalNode<T, I>,
    pub kind: ProbeKind,
    pub independent: bool,
    /// A nested probe sees its immediate parent's columns, excluding that
    /// parent's own outer prefix.
    pub outer_skip: usize,
}

pub enum PhysicalNode<T, I> {
    OneRow,
    BindOuter { input: Box<Self> },
    FunctionScan { function: Arc<PhysicalExpr>, ordinality: bool },
    Append { children: Vec<Self> },
    Values { rows: Vec<Vec<Arc<PhysicalExpr>>> },
    ScalarSubquery { input: Box<Self> },
    ScalarApply { outer: Box<Self>, probes: Vec<ScalarProbe<T, I>> },
    Scan { table: T, access: ScanAccess<I> },
    Filter { input: Box<Self>, predicates: Vec<Arc<PhysicalExpr>> },
    Projection { input: Box<Self>, expressions: Projection, output: RowLayout },
    Sort { input: Box<Self>, keys: Vec<SortKey> },
    Distinct { input: Box<Self>, keys: Vec<SortKey> },
    Aggregate { input: Box<Self>, keys: Vec<SortKey>, expressions: Vec<AggregateExpr> },
    RowNumber { input: Box<Self>, partition: Vec<SortKey>, output: InputSlot },
    Limit { input: Box<Self>, count: u64 },
    SubqueryFilter {
        outer: Box<Self>,
        inner: Inner<T, I>,
        predicates: Vec<Arc<PhysicalExpr>>,
        test: SubqueryTest,
    },
    NestedLoop { outer: Box<Self>, inner: Inner<T, I>, probe: Option<InputSlot>, condition: JoinCondition },
    IndexNestedLoopJoin(IndexNestedLoopJoin<T, I>),
}

impl<T, I> PhysicalNode<T, I> {
    pub fn unary_input(&self) -> Option<&Self> {
        match self {
            Self::BindOuter { input }
            | Self::Filter { input, .. }
            | Self::Projection { input, .. }
            | Self::Sort { input, .. }
            | Self::Distinct { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Limit { input, .. }
            | Self::ScalarSubquery { input }
            | Self::RowNumber { input, .. } => Some(input),
            Self::Append { .. }
            | Self::FunctionScan { .. }
            | Self::ScalarApply { .. }
            | Self::OneRow
            | Self::Values { .. }
            | Self::Scan { .. }
            | Self::IndexNestedLoopJoin(_)
            | Self::NestedLoop { .. }
            | Self::SubqueryFilter { .. } => None,
        }
    }
}

pub mod write;
