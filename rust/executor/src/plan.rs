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

use scalar::{ColumnDesc, InputSlot, PhysicalExpr, RowLayout, LogicalType, ScalarValue};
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

pub enum ScanAccess<I> {
    Table(PrimaryScan),
    Secondary { index: I, key: scalar::ScalarValue },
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
    Count(InputSlot),
    Sum {
        slot: InputSlot,
        result_type: LogicalType,
    },
}

/// The inner child of an index nested loop is a correlated scan. Its key
/// comes from the outer row, and each secondary match is read from the heap.
pub struct IndexProbe<T, I> {
    pub table: T,
    pub index: I,
}

pub struct IndexNestedLoopJoin<T, I> {
    pub outer: Box<PhysicalNode<T, I>>,
    pub inner: IndexProbe<T, I>,
    pub outer_slot: InputSlot,
}

pub enum Projection {
    Expressions { items: Vec<ProjectionItem>, memo_slots: usize },
    /// Assemble ROW constructors from the preceding projection's field vectors.
    AssembleRecords(Vec<LogicalType>),
    /// Keep the leading output columns, discarding hidden sort keys.
    Prefix(usize),
}

#[derive(Debug)]
pub enum ProjectionItem {
    Forward { slot: InputSlot, result_type: LogicalType },
    Collate { slot: InputSlot, result_type: LogicalType },
    Constant(ScalarValue),
    Compute {
        expr: Arc<PhysicalExpr>,
        result_type: LogicalType,
    },
}

impl Projection {
    pub fn bind(
        expressions: Vec<Arc<PhysicalExpr>>,
        columns: &[ColumnDesc],
        memo_slots: usize,
    ) -> Result<Self, scalar::Error> {
        if expressions.len() != columns.len() {
            return Err(scalar::Error::InvalidRow);
        }
        let items = expressions
            .into_iter()
            .zip(columns)
            .map(|(expr, column)| {
                let result_type = column.logical_type.clone();
                if !result_type.has_value_layout() {
                    return Err(scalar::Error::TypeMismatch);
                }
                Ok(match expr.kind() {
                    scalar::PhysicalExprKind::Input(slot) => {
                        ProjectionItem::Forward { slot: *slot, result_type }
                    }
                    scalar::PhysicalExprKind::Collate { input, target }
                        if target == &result_type && let Some(slot) = input.input_slot() =>
                    {
                        ProjectionItem::Collate { slot, result_type }
                    }
                    scalar::PhysicalExprKind::Constant(value) => {
                        ProjectionItem::Constant(value.clone().with_type(&result_type)?)
                    }
                    _ => ProjectionItem::Compute { expr, result_type },
                })
            })
            .collect::<Result<_, scalar::Error>>()?;
        Ok(Self::Expressions { items, memo_slots })
    }
}

pub struct PhysicalPlan<T, I> {
    pub root: PhysicalNode<T, I>,
    pub output: RowLayout,
}

impl<T, I> PhysicalPlan<T, I> {
    /// Only read ahead on a streaming range scan. A limit, point lookup,
    /// ordered diagnostic stage or blocking operator keeps control of pulls.
    pub fn streaming_scan(&self) -> Option<&T> {
        let mut node = &self.root;
        loop {
            match node {
                PhysicalNode::Scan {
                    table,
                    access:
                        ScanAccess::Table(PrimaryScan::Serial(
                            PrimaryKeySelection::Full | PrimaryKeySelection::Range { .. },
                        )),
                } => return Some(table),
                PhysicalNode::Projection { input, expressions } => {
                    if let Projection::Expressions { items, .. } = expressions {
                        if items.iter().any(|item| {
                            matches!(
                                item,
                                ProjectionItem::Compute { expr, .. } if !expr.has_batch_kernel()
                            )
                        }) {
                            return None;
                        }
                    }
                    node = input;
                }
                PhysicalNode::Filter { input, predicates }
                    if predicates
                        .iter()
                        .all(|p| crate::projection::simple_predicate(p)) =>
                {
                    node = input
                }
                _ => return None,
            }
        }
    }
}

/// The inner WHERE filters rows before the quantified comparison runs.
pub enum SubqueryTest {
    Exists { negated: bool },
    Quantified { comparison: Arc<PhysicalExpr>, any: bool },
}

pub enum PhysicalNode<T, I> {
    OneRow,
    Values { rows: Vec<Vec<Arc<PhysicalExpr>>> },
    ScalarSubquery { input: Box<Self>, result_type: LogicalType },
    Scan { table: T, access: ScanAccess<I> },
    Filter { input: Box<Self>, predicates: Vec<Arc<PhysicalExpr>> },
    Projection { input: Box<Self>, expressions: Projection },
    Sort { input: Box<Self>, keys: Vec<SortKey> },
    Distinct { input: Box<Self>, keys: Vec<SortKey> },
    Aggregate { input: Box<Self>, keys: Vec<SortKey>, expressions: Vec<AggregateExpr> },
    RowNumber { input: Box<Self>, partition: Vec<SortKey>, output: InputSlot },
    Limit { input: Box<Self>, count: u64 },
    SubqueryFilter {
        outer: Box<Self>,
        inner: T,
        predicates: Vec<Arc<PhysicalExpr>>,
        test: SubqueryTest,
    },
    NestedLoop { outer: Box<Self>, inner: T, probe: Option<InputSlot> },
    IndexNestedLoopJoin(IndexNestedLoopJoin<T, I>),
}

impl<T, I> PhysicalNode<T, I> {
    pub fn unary_input(&self) -> Option<&Self> {
        match self {
            Self::Filter { input, .. } | Self::Projection { input, .. } |
            Self::Sort { input, .. } | Self::Distinct { input, .. } |
            Self::Aggregate { input, .. } | Self::Limit { input, .. } | Self::ScalarSubquery { input, .. }
            | Self::RowNumber { input, .. } => Some(input),
            Self::OneRow | Self::Values { .. } | Self::Scan { .. } | Self::IndexNestedLoopJoin(_) | Self::NestedLoop { .. } | Self::SubqueryFilter { .. } => None,
        }
    }
}

pub mod write;
