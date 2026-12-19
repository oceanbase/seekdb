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

use scalar::{ColumnDesc, InputSlot, PhysicalExpr, RowLayout, ScalarValue, SqlType};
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
    Range {
        lower: PrimaryKeyOperand,
        upper: PrimaryKeyOperand,
    },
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

pub struct TupleSearch {
    pub comparison: scalar::Comparison,
    pub bound: Vec<scalar::ScalarValue>,
    pub bitmap: bool,
}

pub enum IndexSearch {
    Tuple(TupleSearch),
    Point(scalar::ScalarValue),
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

pub(super) struct BoundSortKey<'a> {
    pub(super) key: SortKey,
    pub(super) declaration: &'a SqlType,
}

impl SortKey {
    pub(super) fn bind_all<'a>(
        keys: &[Self],
        layout: &'a RowLayout,
    ) -> Result<Vec<BoundSortKey<'a>>, scalar::Error> {
        keys.iter()
            .map(|&key| {
                let column = layout.column(key.slot.0).ok_or(scalar::Error::MissingInput)?;
                Ok(BoundSortKey {
                    key,
                    declaration: &column.sql_type,
                })
            })
            .collect()
    }
}

mod aggregate;
pub use aggregate::AggregateCall;

#[derive(Debug)]
pub enum AggregateExpr {
    GroupKey(InputSlot),
    Call(AggregateCall),
    Extremum {
        slot: InputSlot,
        maximum: bool,
    },
    ArrayAgg {
        slot: InputSlot,
        element: sql_types::Oid,
        order: Vec<SortKey>,
    },
    StringAgg {
        slot: InputSlot,
        delimiter: InputSlot,
    },
}

/// The inner child of an index nested loop is a correlated scan. Its key
/// comes from the outer row, and each secondary match is read from the heap.
pub struct IndexProbe<T, I> {
    pub table: T,
    pub index: I,
}

/// Output policy while probing the inner side for one outer row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JoinOutput {
    Matches,
    PreserveLeft { null_width: usize },
    Anti,
}

pub struct JoinCondition {
    /// A derived right input must be evaluated for each left row.
    pub lateral: bool,
    /// Enclosing query columns precede the two local inputs only in ON predicates.
    pub parent_width: usize,
    /// Direct signed equality slots for a bounded lookup on an unindexed table.
    pub lookup: Option<(Vec<InputSlot>, InputSlot)>,
    pub predicates: scalar::ExpressionGroup,
    pub output: JoinOutput,
    /// Number of NULLs to prepend to each unmatched right row.
    pub left_nulls: Option<usize>,
}

pub struct IndexNestedLoopJoin<T, I> {
    pub condition: JoinCondition,
    pub outer: Box<Operator<T, I>>,
    pub inner: IndexProbe<T, I>,
    pub outer_slot: InputSlot,
}

pub enum Projection {
    Expressions {
        items: Vec<ProjectionItem>,
        memo_slots: usize,
        layout: scalar::WorkspaceLayout,
    },
    /// Keep the leading output columns, discarding hidden sort keys.
    Prefix(usize),
}

#[derive(Debug)]
pub enum ProjectionItem {
    Forward(InputSlot),
    Constant(ScalarValue),
    Compute {
        expr: Arc<PhysicalExpr>,
        result_type: SqlType,
    },
}

impl Projection {
    /// A contiguous prefix can be returned in the child's output buffer.
    pub(crate) fn prefix_width(&self) -> Option<usize> {
        match self {
            Self::Prefix(width) => Some(*width),
            Self::Expressions { items, .. } => items
                .iter()
                .enumerate()
                .all(|(index, item)| matches!(item, ProjectionItem::Forward(slot) if slot.0 == index))
                .then_some(items.len()),
        }
    }

    pub fn bind(
        expressions: Vec<Arc<PhysicalExpr>>,
        columns: &[ColumnDesc],
        memo_slots: usize,
    ) -> Result<Self, scalar::Error> {
        if expressions.len() != columns.len() {
            return Err(scalar::Error::InvalidRow);
        }
        let mut layout = scalar::WorkspaceLayout::default();
        let items = expressions
            .into_iter()
            .zip(columns)
            .enumerate()
            .map(|(slot, (expr, column))| {
                let result_type = &column.sql_type;
                if !result_type.supports_value() {
                    return Err(scalar::Error::TypeMismatch);
                }
                let mut compute = |expr| ProjectionItem::Compute {
                    expr: layout.bind_output(expr, slot),
                    result_type: result_type.clone(),
                };
                Ok(match expr.kind() {
                    scalar::PhysicalExprKind::Input(slot) => {
                        let source = expr.result_type();
                        if !source.is_null() && source != result_type {
                            return Err(scalar::Error::TypeMismatch);
                        }
                        ProjectionItem::Forward(*slot)
                    }
                    scalar::PhysicalExprKind::Collate { input, target } if target == result_type => {
                        let Some(slot) = input.input_slot() else {
                            return Ok(compute(expr));
                        };
                        let source = input.result_type();
                        if !result_type.is_text()
                            || (!source.is_null()
                                && (source.text_collation() != result_type.text_collation()
                                    || source.with_collation_oid(result_type.collation_oid()).as_ref()
                                        != Some(result_type)))
                        {
                            return Err(scalar::Error::TypeMismatch);
                        }
                        ProjectionItem::Forward(slot)
                    }
                    scalar::PhysicalExprKind::Constant(value) => {
                        validate_projection_result(value, expr.result_type(), result_type)?;
                        ProjectionItem::Constant(value.clone())
                    }
                    _ => compute(expr),
                })
            })
            .collect::<Result<_, scalar::Error>>()?;
        Ok(Self::Expressions {
            items,
            memo_slots,
            layout,
        })
    }
}

pub(super) fn validate_projection_result(
    value: &ScalarValue,
    source: &SqlType,
    target: &SqlType,
) -> Result<(), scalar::Error> {
    // Aliases and size modifiers can share a payload within a SQL family.
    // A different family or comparison rule needs an explicit expression.
    if !value.is_null() && source != target {
        let same_family = (source.is_integer() && target.is_integer())
            || (source.is_decimal() && target.is_decimal())
            || (source.is_binary_string() && target.is_binary_string())
            || source
                .text_collation()
                .is_some_and(|c| target.text_collation() == Some(c));
        if !same_family {
            return Err(scalar::Error::TypeMismatch);
        }
    }
    value.validate_type(target)?;
    Ok(())
}

/// Immutable after lowering. A child plan can be consumed during composition,
/// but no execution can change its bindings or layout.
pub struct PhysicalPlan<T, I> {
    pub(crate) root: Operator<T, I>,
    pub(crate) output: RowLayout,
    pub(crate) ordered: bool,
    pub(crate) parallel: bool,
    pub(crate) scan_slots: Option<Vec<usize>>,
    pub(crate) resources: usize,
    pub(crate) operator_count: usize,
}

impl<T, I> PhysicalPlan<T, I> {
    pub fn new(root: Operator<T, I>, output: RowLayout) -> Self {
        let ordered = crate::projection::needs_row_order(&root);
        let scan_slots = crate::projection::scan_slots(&root);
        let mut parallel = false;
        let mut resources = 0;
        let mut operator_count = 0;
        root.visit(&mut |node| {
            operator_count += 1;
            parallel |= matches!(
                node,
                Operator::TableScan(TableScanOperator {
                    access: ScanAccess::Table(PrimaryScan::ParallelRanges(_)),
                    ..
                })
            );
            if matches!(
                node,
                Operator::IndexNestedLoopJoin(_)
                    | Operator::NestedLoop {
                        condition: JoinCondition { lateral: false, .. },
                        ..
                    }
            ) {
                operator_count += 1; // implicit right probe
            }
            if matches!(
                node,
                Operator::TableScan(_) | Operator::IndexNestedLoopJoin(_) | Operator::NestedLoop { .. }
            ) {
                resources += 1;
            }
        });
        Self {
            root,
            output,
            ordered,
            parallel,
            scan_slots,
            resources,
            operator_count,
        }
    }

    pub fn root(&self) -> &Operator<T, I> {
        &self.root
    }
    pub fn output(&self) -> &RowLayout {
        &self.output
    }
    pub fn into_parts(self) -> (Operator<T, I>, RowLayout) {
        (self.root, self.output)
    }

    /// Only read ahead on a streaming range scan. A limit, point lookup,
    /// ordered diagnostic stage or blocking operator keeps control of pulls.
    pub fn streaming_scan(&self) -> Option<&T> {
        let mut node = &self.root;
        loop {
            match node {
                Operator::TableScan(TableScanOperator {
                    table,
                    access:
                        ScanAccess::Table(PrimaryScan::Serial(
                            PrimaryKeySelection::Full | PrimaryKeySelection::Range { .. },
                        )),
                }) => return Some(table),
                Operator::Projection(ProjectionOperator { input, expressions }) => {
                    if let Projection::Expressions { items, .. } = expressions {
                        if items
                            .iter()
                            .any(|item| matches!(item, ProjectionItem::Compute { .. }))
                        {
                            return None;
                        }
                    }
                    node = input;
                }
                Operator::Filter(FilterOperator { input, predicates })
                    if predicates.iter().all(|p| crate::projection::simple_predicate(p)) =>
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
    Exists {
        negated: bool,
        /// A single correlated equality can reuse the same inner key set as IN.
        membership: Option<(InputSlot, InputSlot)>,
    },
    Quantified {
        comparison: scalar::ExpressionGroup,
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
    IntegerExists {
        outer: InputSlot,
        inner: InputSlot,
    },
    /// The first row of an unordered integer equality scan, including NULL.
    FirstInteger {
        key: Arc<PhysicalExpr>,
        inner: InputSlot,
        output: InputSlot,
    },
}

pub struct ScalarProbe<T, I> {
    pub input: Operator<T, I>,
    pub kind: ProbeKind,
    pub independent: bool,
    /// A nested probe sees its immediate parent's columns, excluding that
    /// parent's own outer prefix.
    pub outer_skip: usize,
}

pub struct TableScanOperator<T, I> {
    pub table: T,
    pub access: ScanAccess<I>,
}

pub struct ProjectionOperator<T, I> {
    pub input: Box<Operator<T, I>>,
    pub expressions: Projection,
}

pub struct FilterOperator<T, I> {
    pub input: Box<Operator<T, I>>,
    pub predicates: scalar::ExpressionGroup,
}

pub struct LimitOperator<T, I> {
    pub input: Box<Operator<T, I>>,
    pub count: u64,
    pub offset: u64,
}

/// One read-only operator in the physical plan. All mutable data lives in its execution state.
pub enum Operator<T, I> {
    OneRow,
    BindOuter {
        input: Box<Self>,
    },
    FunctionScan {
        function: Arc<PhysicalExpr>,
        ordinality: bool,
    },
    Append {
        children: Vec<Self>,
    },
    Values {
        rows: Vec<scalar::ExpressionGroup>,
    },
    ScalarSubquery {
        input: Box<Self>,
        result_type: SqlType,
    },
    ScalarApply {
        outer: Box<Self>,
        probes: Vec<ScalarProbe<T, I>>,
    },
    TableScan(TableScanOperator<T, I>),
    Filter(FilterOperator<T, I>),
    Projection(ProjectionOperator<T, I>),
    Sort {
        input: Box<Self>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
    },
    Distinct {
        input: Box<Self>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
    },
    Aggregate {
        input: Box<Self>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
        expressions: Vec<AggregateExpr>,
    },
    RowNumber {
        function: sql_function::WindowInfo,
        input: Box<Self>,
        input_layout: Arc<RowLayout>,
        partition: Vec<SortKey>,
        output: InputSlot,
    },
    Limit(LimitOperator<T, I>),
    SubqueryFilter {
        outer: Box<Self>,
        inner: Inner<T, I>,
        predicates: scalar::ExpressionGroup,
        test: SubqueryTest,
    },
    NestedLoop {
        outer: Box<Self>,
        inner: Inner<T, I>,
        probe: Option<InputSlot>,
        condition: JoinCondition,
    },
    IndexNestedLoopJoin(IndexNestedLoopJoin<T, I>),
}

impl<T, I> Operator<T, I> {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::OneRow => "OneRow",
            Self::BindOuter { .. } => "BindOuter",
            Self::FunctionScan { .. } => "FunctionScan",
            Self::Append { .. } => "Append",
            Self::Values { .. } => "Values",
            Self::ScalarSubquery { .. } => "ScalarSubquery",
            Self::ScalarApply { .. } => "ScalarApply",
            Self::TableScan(_) => "TableScan",
            Self::Filter(_) => "Filter",
            Self::Projection(_) => "Projection",
            Self::Sort { .. } => "Sort",
            Self::Distinct { .. } => "Distinct",
            Self::Aggregate { .. } => "Aggregate",
            Self::RowNumber { .. } => "RowNumber",
            Self::Limit(_) => "Limit",
            Self::SubqueryFilter { .. } => "SubqueryFilter",
            Self::NestedLoop { .. } => "NestedLoop",
            Self::IndexNestedLoopJoin(_) => "IndexNestedLoopJoin",
        }
    }

    fn visit(&self, visit: &mut impl FnMut(&Self)) {
        visit(self);
        match self {
            Self::Append { children } => {
                for child in children {
                    child.visit(visit);
                }
            }
            Self::ScalarApply { outer, probes } => {
                outer.visit(visit);
                for probe in probes {
                    probe.input.visit(visit);
                }
            }
            Self::IndexNestedLoopJoin(join) => join.outer.visit(visit),
            Self::NestedLoop { outer, inner, .. } | Self::SubqueryFilter { outer, inner, .. } => {
                outer.visit(visit);
                if let Inner::Query(plan) = inner {
                    plan.root.visit(visit);
                }
            }
            _ => {
                if let Some(input) = self.unary_input() {
                    input.visit(visit);
                }
            }
        }
    }

    pub fn unary_input(&self) -> Option<&Self> {
        match self {
            Self::BindOuter { input }
            | Self::Filter(FilterOperator { input, .. })
            | Self::Projection(ProjectionOperator { input, .. })
            | Self::Sort { input, .. }
            | Self::Distinct { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Limit(LimitOperator { input, .. })
            | Self::ScalarSubquery { input, .. }
            | Self::RowNumber { input, .. } => Some(input),
            Self::Append { .. }
            | Self::FunctionScan { .. }
            | Self::ScalarApply { .. }
            | Self::OneRow
            | Self::Values { .. }
            | Self::TableScan(_)
            | Self::IndexNestedLoopJoin(_)
            | Self::NestedLoop { .. }
            | Self::SubqueryFilter { .. } => None,
        }
    }
}

pub mod write;
