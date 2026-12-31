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

//! Physical operators shared by the optimizer, plan builder and executor.
//! They describe a selected path without owning storage or execution state.

use physical_expr::{ExpressionGroup, InputSlot, PhysicalExpr, PhysicalExprKind, WorkspaceLayout};
use sql_types::{ColumnDesc, RowLayout, SqlType};
use values::ScalarValue;
use std::ops::{Bound, RangeInclusive};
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
    Range { lower: Bound<PrimaryKeyOperand>, upper: Bound<PrimaryKeyOperand> },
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

#[derive(Clone, Copy)]
pub enum HeapFetch {
    Condition(usize),
    /// The two bounds are inclusive endpoints of the same signed tuple key.
    BoundedRange,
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
    pub bound: Vec<values::ScalarValue>,
    pub bitmap: bool,
}

/// A covering scan projecting one signed key after an equality prefix.
#[derive(Clone)]
pub struct IndexEndpoint {
    pub parameter: Option<(InputSlot, sql_types::postgres::Comparison)>,
    pub descending: bool,
    pub nulls_first: bool,
    pub prefix: Vec<i64>,
    pub lower: i64,
    pub upper: i64,
    pub reverse: bool,
}

impl IndexEndpoint {
    /// Intersect the physical bounds with a new outer-row comparison.
    /// An open boundary at a type extreme represents an empty scan.
    pub fn restrict(&mut self, op: sql_types::postgres::Comparison, value: i64) -> bool {
        use sql_types::postgres::Comparison::*;
        match op {
            Lt => {
                let Some(n) = value.checked_sub(1) else { return false };
                self.upper = self.upper.min(n);
            }
            Le => self.upper = self.upper.min(value),
            Gt => {
                let Some(n) = value.checked_add(1) else { return false };
                self.lower = self.lower.max(n);
            }
            Ge => self.lower = self.lower.max(value),
            Eq => {
                self.lower = self.lower.max(value);
                self.upper = self.upper.min(value);
            }
            _ => return false,
        }
        self.lower <= self.upper
    }
}

pub enum IndexSearch {
    Endpoint(IndexEndpoint),
    /// A statement parameter supplies the leading equality key at scan open.
    ParameterPrefix {
        parameter: usize,
        bitmap: bool,
        /// Expected matches before binding a value, and the cost of finding
        /// their locators. The full path cost also includes heap visits.
        rows: f64,
        index_cost: f64,
        cost: f64,
    },
    /// A strict signed range bound from the current outer row.
    OuterRange { slot: InputSlot, comparison: sql_types::postgres::Comparison },
    /// Fetch the matching heap rows from a signed parameterized scan.
    OuterSigned { slot: InputSlot, comparison: sql_types::postgres::Comparison },
    /// Equality parameter supplied by the current outer join row.
    Outer { slot: InputSlot, position: usize, covered: bool },
    /// A FULL USING output probes with the first present input key.
    OuterCoalesce(Vec<InputSlot>),
    /// Union of leading-key equalities supplied by one outer row.
    OuterAny(Vec<InputSlot>),
    /// Single leading equality with heap-order bitmap visits.
    OuterBitmap(InputSlot),
    /// Union equality probes in a single heap bitmap, ignoring NULL keys.
    OuterBitmapKeys(Vec<InputSlot>),
    /// Equalities on consecutive keys, possibly from different enclosing rows.
    OuterTuple { slots: Vec<InputSlot>, covered: bool },
    Tuple(TupleSearch),
    Point(values::ScalarValue),
    SignedRange { lower: i64, upper: i64 },
}

pub enum ScanAccess<I> {
    /// Union index hits by physical row locator before visiting the heap.
    BitmapOr(Vec<(I, TupleSearch)>),
    /// One equality search per index, evaluated against a nested loop's outer row.
    BitmapProbes { intersection: bool, paths: Vec<(I, Arc<PhysicalExpr>)> },
    Table(PrimaryScan),
    Secondary { index: I, key: IndexSearch },
    Ann(AnnSearch),
    Fulltext(FulltextSearch),
}

/// A component of a typed equality probe, in declared key order.
pub enum KeyArgument {
    Value(values::ScalarValue),
    Parameter(usize),
}

pub enum PrimaryScan {
    Point(Vec<KeyArgument>),
    Serial(PrimaryKeySelection),
    /// Adjacent ranges in ascending order covering the signed primary-key space.
    ParallelRanges(Box<[RangeInclusive<i64>]>),
}

#[derive(Clone, Copy, Debug)]
pub struct SortKey {
    pub comparison: sql_types::query::SortComparison,
    pub slot: InputSlot,
    pub descending: bool,
    pub nulls_first: bool,
}

pub struct BoundSortKey<'a> {
    pub key: SortKey,
    pub declaration: &'a SqlType,
    comparison: BoundComparison,
}

enum BoundComparison {
    Signed,
    Text(charset::TextCollation),
    General,
}

impl BoundSortKey<'_> {
    /// Resolve simple comparisons once per key. NULL placement, direction
    /// and specialized operator families remain with the caller.
    #[inline]
    pub fn simple_order(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
    ) -> Result<Option<std::cmp::Ordering>, values::Error> {
        Ok(match self.comparison {
            BoundComparison::Signed => left.as_i64()?.zip(right.as_i64()?).map(|(a, b)| a.cmp(&b)),
            BoundComparison::Text(rule) => left.as_bytes()?.zip(right.as_bytes()?)
                .map(|(a, b)| rule.compare(a, b)),
            BoundComparison::General => None,
        })
    }
}

impl SortKey {
    pub fn bind_all<'a>(
        keys: &[Self],
        layout: &'a RowLayout,
    ) -> Result<Vec<BoundSortKey<'a>>, physical_expr::Error> {
        keys.iter()
            .map(|&key| {
                let column = layout.column(key.slot.0).ok_or(physical_expr::Error::MissingInput)?;
                use sql_types::{query::SortComparison, Oid};
                let declaration = &column.sql_type;
                let comparison = match (key.comparison, declaration.builtin()) {
                    (SortComparison::Default, Some(Oid::INT2 | Oid::INT4 | Oid::INT8)) => BoundComparison::Signed,
                    (SortComparison::Default, Some(Oid::TEXT | Oid::VARCHAR)) => declaration.text_collation()
                        .map_or(BoundComparison::General, BoundComparison::Text),
                    _ => BoundComparison::General,
                };
                Ok(BoundSortKey { key, declaration, comparison })
            })
            .collect()
    }
}

/// The grouping columns lead the sort. Ordered aggregate inputs follow.
pub struct GroupingSet {
    pub order: Vec<SortKey>,
    pub key_count: usize,
}

/// Integer arrays are canonicalized on input, including bounds and NULLs.
pub fn hashable_group_column(ty: &SqlType) -> bool {
    use sql_types::Oid;
    ty.is_signed_integer() || ty.is_decimal() || matches!(ty.builtin(), Some(Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY))
        || (ty.builtin() == Some(Oid::TEXT)
        && ty.text_collation() == Some(charset::TextCollation::C))
}

/// Multiple grouping sets currently support independent integer keys.
pub fn hash_group_keys(sets: &[GroupingSet], layout: &RowLayout, exprs: &[AggregateExpr]) -> bool {
    !sets.is_empty()
        && exprs.iter().all(|e| matches!(e, AggregateExpr::GroupKey(_) | AggregateExpr::Grouping(_)))
        && sets.iter().any(|set| set.key_count > 0)
        && sets.iter().all(|set| {
            if set.key_count == 0 { return true; }
            set.key_count == set.order.len() && set.order.iter().all(|key|
                layout.column(key.slot.0).is_some_and(|c|
                    if sets.len() == 1 { hashable_group_column(&c.sql_type) }
                    else { set.key_count == 1 && c.sql_type.is_signed_integer() }))
        })
}

use crate::AggregateCall;

#[derive(Clone, Debug)]
pub enum TransitionPhase {
    Serial,
    Splittable(Arc<Transition>),
    Partial,
    Combine,
}

#[derive(Clone, Debug)]
pub struct Transition {
    pub phase: TransitionPhase,
    pub step_oid: sql_types::Oid,
    pub state_oid: sql_types::Oid,
    /// Number of contiguous argument slots before prepending the state.
    pub arity: usize,
    pub step: Arc<PhysicalExpr>,
    pub inverse: Option<Arc<PhysicalExpr>>,
    pub finish: Option<Arc<PhysicalExpr>>,
    pub strict: bool,
    pub initial: ScalarValue,
}

#[derive(Clone, Debug)]
pub struct OrderedSetCall {
    pub kind: sql_types::postgres::builtins::procedure::OrderedSet,
    pub direct: Vec<Arc<PhysicalExpr>>,
    /// Input slots of the grouping expressions used by the direct arguments.
    pub group_slots: Vec<InputSlot>,
    pub element: sql_types::Oid,
    pub multiple: bool,
    pub start: InputSlot,
    pub order: Vec<SortKey>,
    pub filter: Option<InputSlot>,
}

#[derive(Clone, Debug)]
pub enum AggregateExpr {
    OrderedSet(Box<OrderedSetCall>),
    /// The inner call sees a compact row starting at slot zero.
    Ordered {
        distinct: bool,
        presorted: bool,
        call: Box<AggregateExpr>,
        start: InputSlot,
        keys: Vec<SortKey>,
        filter: Option<InputSlot>,
        layout: RowLayout,
    },
    /// Read an earlier user transition without advancing it a second time.
    SharedFinal {
        source: usize,
        program: Arc<Transition>,
    },
    User {
        program: Arc<Transition>,
        slot: InputSlot,
        filter: Option<InputSlot>,
        order: Vec<SortKey>,
        distinct: bool,
        presorted: bool,
    },
    Call(AggregateCall),
    Grouping(Vec<InputSlot>),
    GroupKey(InputSlot),
    /// Proven constant within the group, including the null value.
    Dependent(InputSlot),
    CountAll,
    // Both stages compare ordinary SQL values. The slot type alone cannot
    // distinguish an original argument from a partition's winning value.
    Extremum { slot: InputSlot, maximum: bool, phase: TransitionPhase },
    /// With a key slot, aggregate object fields instead of array elements.
    JsonAgg {
        kind: sql_types::postgres::builtins::procedure::JsonAggregate,
        slot: InputSlot,
        key: Option<InputSlot>,
        filter: Option<InputSlot>,
        distinct: bool,
        structured: bool,
    },
    ArrayAgg { slot: InputSlot, element: sql_types::Oid, order: Vec<SortKey>, filter: Option<InputSlot>, distinct: bool },
    StringAgg { slot: InputSlot, delimiter: InputSlot },
    // Worker states are private binary tuples, never SQL-visible values.
    PartialString { slot: InputSlot, delimiter: InputSlot },
    PartialArray { slot: InputSlot, element: sql_types::Oid },
    CombineString(InputSlot),
    CombineArray { slot: InputSlot, element: sql_types::Oid },
    Count(InputSlot),
    /// Input is ordered by the group keys followed by this slot.
    CountDistinct(InputSlot),
    NumericSum(InputSlot),
    Sum { slot: InputSlot, result_type: SqlType },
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
    /// Emit the outer row alone on its first qualifying match.
    Semi,
    PreserveLeft { null_width: usize },
    Anti,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InnerReuse {
    Scan,
    /// A partial aggregate on one integer equality. A failed in-memory
    /// build may rescan the base table and emit one state per matching row.
    EagerAggregate,
    /// Build directly from total scalar probes or rescan them per outer row.
    ScalarHash,
    /// Reopen an independent query per outer row, without binding that row
    /// as a parameter or retaining results between probes.
    Rescan,
    /// A reversed index loop must not evaluate a computed ON key when
    /// the original left input is empty. Remember its presence once.
    CheckNonEmpty,
    /// Exact integer or binary-collated text lookup parameter, including SQL NULL.
    Memoize { slot: InputSlot, column: u64 },
    /// A filtered scalar result depends on both the comparison value
    /// and the parameter of the underlying scan.
    MemoizePair { slots: [InputSlot; 2] },
    /// Complete outer dependencies of a projected lateral scan.
    MemoizeBinary { first: InputSlot, second: Option<InputSlot> },
    Materialize,
    /// Every join predicate references only the inner table. Prefilter
    /// the buffer and retain the predicates for an unbuffered fallback.
    Filtered { outer_width: usize },
    Empty,
}

impl InnerReuse {
    /// The rest of the statement must still be able to build and
    /// consume the outer relation and produce the join result.
    pub const fn buffer_limit(statement_bytes: usize) -> usize {
        statement_bytes / 4
    }
}

#[derive(Clone, Copy)]
pub struct RecordKey {
    pub input: InputSlot,
    pub field: usize,
    pub ty: sql_types::Oid,
}

pub enum JoinMethod {
    /// Recompute the inner leaf interval for each outer row. The join
    /// predicate still checks every candidate, including boundary leaves.
    PartitionLoop {
        outer: InputSlot,
        comparison: sql_types::postgres::Comparison,
        ranges: Vec<(i64, i64)>,
    },
    NestedLoop { probe: Option<InputSlot> },
    Hash { outer: Vec<InputSlot>, inner: InputSlot },
    /// Evaluate the build expression against the inner row and the current
    /// enclosing tuple. Its lookup belongs to one lateral invocation.
    ParameterizedHash { outer: InputSlot, inner: Arc<PhysicalExpr> },
    RecordHash { outer: RecordKey, inner: RecordKey },
    HashPairs { keys: Vec<(InputSlot, InputSlot)>, build_left: bool, widths: (usize, usize) },
    Merge { keys: Vec<(InputSlot, InputSlot)> },
    /// Merge on descending keys with NULLs first on both inputs.
    MergeDescending { keys: Vec<(InputSlot, InputSlot)> },
    /// Keyless full merge. The inputs form one group, or two disjoint groups.
    ConstantFull { matches: bool },
    /// Integer fields sort independently, with member nulls ordered last.
    RecordMerge { left: InputSlot, right: InputSlot, fields: Vec<sql_types::SqlType> },
    /// A nested FULL USING key takes the first non-NULL input on each side.
    MergeUsing { left: Vec<InputSlot>, right: Vec<InputSlot> },
    /// The only output is the multiplicity of each probe key.
    CountedHash { probe: InputSlot },
    /// Emit each build tuple once, on its first successful probe.
    HashRightSemi { keys: Vec<(InputSlot,InputSlot)>, widths:(usize,usize) },
    /// Stream exclusion keys on the left and return unmatched right rows.
    MergeRightAnti { exclusion: InputSlot, candidate: InputSlot },
    /// Use a right-hand merge key as the ordered driver of a left join.
    MergeFromRight { keys: Vec<(InputSlot, InputSlot)> },
    /// Full merge driven by an ordered right input. Both sides are sorted.
    OrderedFull { keys: Vec<(InputSlot, InputSlot)>, descending: Vec<bool> },
}

/// Receives storage retained by a join method beyond its inline fields.
/// Report vectors with their capacity and borrow shared expressions so the
/// caller can deduplicate them across the entire statement.
pub trait IJoinStorage {
    fn buffer<T>(&mut self, items: &Vec<T>);
    fn expression(&mut self, expression: &PhysicalExpr);
}

impl JoinMethod {
    pub fn visit_storage(&self, storage: &mut impl IJoinStorage) {
        // Name inline fields too: adding an owned field needs a decision
        // about its retained storage even for an existing join method.
        match self {
            Self::PartitionLoop { outer: _, comparison: _, ranges } => storage.buffer(ranges),
            Self::ParameterizedHash { outer: _, inner } => storage.expression(inner),
            Self::Hash { outer, inner: _ } => storage.buffer(outer),
            Self::HashPairs { keys, build_left: _, widths: _ }
            | Self::Merge { keys }
            | Self::MergeDescending { keys }
            | Self::MergeFromRight { keys }
            | Self::HashRightSemi { keys, widths: _ } => storage.buffer(keys),
            Self::OrderedFull { keys, descending } => {
                storage.buffer(keys);
                storage.buffer(descending);
            }
            Self::MergeUsing { left, right } => {
                storage.buffer(left);
                storage.buffer(right);
            }
            Self::RecordMerge { left: _, right: _, fields } => storage.buffer(fields),
            Self::NestedLoop { probe: _ }
            | Self::RecordHash { outer: _, inner: _ }
            | Self::ConstantFull { matches: _ }
            | Self::CountedHash { probe: _ }
            | Self::MergeRightAnti { exclusion: _, candidate: _ } => {}
        }
    }
}

pub struct JoinCondition<T, I> {
    pub reuse: InnerReuse,
    /// Lazy values after the enclosing and local columns of an ON clause.
    pub on_probes: Vec<ScalarProbe<T, I>>,
    /// A derived right input must be evaluated for each left row.
    pub lateral: bool,
    /// Enclosing query columns precede the two local inputs only in ON predicates.
    pub parent_width: usize,
    pub predicates: ExpressionGroup,
    pub output: JoinOutput,
    /// Number of NULLs to prepend to each unmatched right row.
    pub left_nulls: Option<usize>,
}

pub struct IndexNestedLoopJoin<T, I> {
    pub condition: JoinCondition<T, I>,
    pub outer: Box<Operator<T, I>>,
    pub inner: IndexProbe<T, I>,
    pub outer_slot: InputSlot,
    /// An equality constraint on the second field of a packed index.
    pub suffix: Option<i16>,
}

#[derive(Clone)]
pub enum Projection {
    Expressions {
        items: Vec<ProjectionItem>,
        memo_slots: usize,
        layout: WorkspaceLayout,
    },
    /// Keep the leading output columns, discarding hidden sort keys.
    Prefix(usize),
}

#[derive(Clone, Debug)]
pub enum ProjectionItem {
    Forward(InputSlot),
    Constant(ScalarValue, ColumnDesc),
    Compute {
        expr: Arc<PhysicalExpr>,
        result_type: SqlType,
    },
}

impl Projection {
    /// A contiguous prefix can be returned in the child's output buffer.
    pub fn prefix_width(&self) -> Option<usize> {
        match self {
            Self::Prefix(width) => Some(*width),
            Self::Expressions { items, .. } => items
                .iter()
                .enumerate()
                .all(|(index, item)| matches!(item, ProjectionItem::Forward(slot) if slot.0 == index))
                .then_some(items.len()),
        }
    }

    /// Planner rewrites can move computed items to a different output slot.
    /// Bind their destinations after the final item order has been chosen.
    pub fn from_items(items: Vec<ProjectionItem>, memo_slots: usize) -> Self {
        let mut layout = WorkspaceLayout::default();
        let items = items.into_iter().enumerate().map(|(slot, item)| match item {
            ProjectionItem::Compute { expr, result_type } => ProjectionItem::Compute {
                expr: layout.bind_output(expr, slot),
                result_type,
            },
            other => other,
        }).collect();
        Self::Expressions { items, memo_slots, layout }
    }

    pub fn bind(
        expressions: Vec<Arc<PhysicalExpr>>,
        columns: &[ColumnDesc],
        memo_slots: usize,
    ) -> Result<Self, physical_expr::Error> {
        if expressions.len() != columns.len() {
            return Err(physical_expr::Error::InvalidRow);
        }
        let items = expressions
            .into_iter()
            .zip(columns)
            .map(|(expr, column)| {
                let result_type = &column.sql_type;
                if !result_type.supports_projection() {
                    return Err(physical_expr::Error::TypeMismatch);
                }
                Ok(match expr.kind() {
                    physical_expr::PhysicalExprKind::Input(slot) => {
                        let source = expr.result_type();
                        if !source.is_null() && source != result_type {
                            return Err(physical_expr::Error::TypeMismatch);
                        }
                        ProjectionItem::Forward(*slot)
                    }
                    physical_expr::PhysicalExprKind::Collate { input, target } if target == result_type => {
                        let Some(slot) = input.input_slot() else {
                            return Ok(ProjectionItem::Compute { expr, result_type: result_type.clone() });
                        };
                        let source = input.result_type();
                        if !result_type.is_text()
                            || (!source.is_null()
                                && (source.text_collation() != result_type.text_collation()
                                    || source
                                        .with_collation_oid(result_type.collation_oid())
                                        .as_ref()
                                        != Some(result_type)))
                        {
                            return Err(physical_expr::Error::TypeMismatch);
                        }
                        ProjectionItem::Forward(slot)
                    }
                    physical_expr::PhysicalExprKind::Constant(value) => {
                        validate_projection_result(value, expr.result_type(), result_type)?;
                        ProjectionItem::Constant(value.clone(), column.clone())
                    }
                    _ => ProjectionItem::Compute { expr, result_type: result_type.clone() },
                })
            })
            .collect::<Result<_, physical_expr::Error>>()?;
        Ok(Self::from_items(items, memo_slots))
    }
}

pub fn validate_projection_result(
    value: &ScalarValue,
    source: &SqlType,
    target: &SqlType,
) -> Result<(), physical_expr::Error> {
    // Aliases and size modifiers can share a payload within a SQL family.
    // A different family or comparison rule needs an explicit expression.
    if !value.is_null() && source != target {
        let same_family = (source.is_integer() && target.is_integer())
            || (source.is_decimal() && target.is_decimal())
            || (source.is_binary_string() && target.is_binary_string())
            || source.text_collation().is_some_and(|c| target.text_collation() == Some(c));
        if !same_family {
            return Err(physical_expr::Error::TypeMismatch);
        }
    }
    value.validate_type(target)?;
    Ok(())
}

pub struct PhysicalPlan<T, I> {
    pub root: Operator<T, I>,
    pub output: RowLayout,
}

/// Every conjunct compares the same inner text column to an outer
/// expression. Reversed operators retain their original evaluation order.
pub struct TextProbe {
    pub inner: InputSlot,
    pub keys: Vec<(Arc<PhysicalExpr>, bool)>,
}

impl TextProbe {
    pub fn hashed(&self) -> bool { self.keys.iter().all(|(_, reversed)| !reversed) }
}

/// The inner WHERE filters rows before the quantified comparison runs.
pub enum SubqueryTest {
    Exists {
        negated: bool,
        /// Immutable inner restrictions can be evaluated during materialization.
        local: Vec<usize>,
        outer_width: usize,
        /// A single correlated equality can reuse the same inner key set as IN.
        membership: Option<(InputSlot, InputSlot)>,
    },
    Quantified {
        comparison: Arc<PhysicalExpr>,
        any: bool,
        text: Option<TextProbe>,
        /// Computed outer key for independent numeric membership. Probe the
        /// retained set once per outer row using the inner column's type.
        numeric_probe: Option<(Arc<PhysicalExpr>, InputSlot)>,
        /// Direct integer pairs for row equality. Each tuple holds an
        /// outer slot and a local inner slot.
        pair: Option<[(InputSlot, InputSlot); 2]>,
        /// Direct integer inputs for an independent equality membership test.
        membership: Option<(InputSlot, InputSlot)>,
    },
}

impl SubqueryTest {
    /// Only a direct table needs an explicit buffer. An independent
    /// query already returns retained rows.
    fn materializes(&self, predicate_count: usize) -> bool {
        match self {
            Self::Exists { membership, local, .. } => membership.is_none() && local.len() < predicate_count,
            Self::Quantified { text, .. } => text.as_ref().is_some_and(|probe| !probe.hashed()),
        }
    }

    pub fn builds_keys(&self) -> bool {
        match self {
            Self::Exists { membership, .. } => membership.is_some(),
            Self::Quantified { numeric_probe, membership, text, pair, .. } => {
                numeric_probe.is_some() || membership.is_some() || pair.is_some()
                    || text.as_ref().is_some_and(TextProbe::hashed)
            }
        }
    }
}

/// A base scan can be reopened (and probed) directly. An independent
/// subplan produces rows that a nested loop may need to revisit.
pub enum Inner<T, I> {
    Table(T),
    Query(Box<PhysicalPlan<T, I>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExistsStrategy {
    Rescan,
    HashInner,
    HashOuter,
}

#[derive(Clone)]
pub enum ScalarOutput {
    Unspecified,
    /// Only EXPLAIN retains the domain of folded projection slots.
    Layout(RowLayout),
    /// An aggregate lowered to one independent endpoint probe.
    MinMax,
}

pub enum ProbeKind {
    Scalar(ScalarOutput),
    /// An obligatory boolean condition over parameters of this invocation.
    StartupFilter,
    Row(Vec<SqlType>),
    RowTest {
        comparison: Arc<PhysicalExpr>,
        any: bool,
        materialize: bool,
        output: Option<Box<RowLayout>>,
    },
    /// Preserve the declared type so execution can select the storage codec.
    Array { element: SqlType, result: SqlType },
    /// Only EXPLAIN retains this layout. The executor tests for a row
    /// without consuming its fields, including any folded literals.
    Exists(Option<RowLayout>),
    /// EXISTS over a single table with one direct correlated equality.
    IntegerExists { outer: InputSlot, inner: InputSlot, strategy: ExistsStrategy },
    /// An unordered scalar equality lookup. Only LIMIT 1 can ignore a
    /// second row matching the requested key.
    IntegerLookup { key: Arc<PhysicalExpr>, inner: InputSlot, output: InputSlot, first_only: bool },
}

/// Lifetime of a lazily evaluated subquery result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeScope {
    /// Depends on the current row.
    Row,
    /// Depends on an ancestor binding. A rescan supplies new bindings.
    Scan,
    /// Independent of all outer bindings, including across rescans.
    Statement,
}

pub struct ScalarProbe<T, I> {
    pub input: Operator<T, I>,
    pub kind: ProbeKind,
    pub scope: ProbeScope,
}

impl<T, I> ScalarProbe<T, I> {
    pub fn fixed_for_scan(&self) -> bool {
        self.scope != ProbeScope::Row
    }

    /// Only a single literal over one row is independent of evaluation
    /// order, errors and side effects. Never merge a general expression.
    pub fn literal(&self) -> Option<(&ScalarValue, &ColumnDesc)> {
        if !self.fixed_for_scan() || !matches!(self.kind, ProbeKind::Scalar(_)) {
            return None;
        }
        let Operator { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, memo_slots: 0, .. },
        }, .. } = &self.input else { return None };
        let [ProjectionItem::Constant(value, column)] = items.as_slice() else { return None };
        let row = match input.as_ref() {
            Operator { kind: OperatorKind::BindOuter { input }, .. } => input.as_ref(),
            node => node,
        };
        matches!(row, Operator { kind: OperatorKind::OneRow, .. }).then_some((value, column))
    }

    /// Resolve independent bindings to lazy slots once per invocation.
    /// Boolean and signed integer literals use the same signed physical
    /// representation. NULL and all other representations stay separate.
    pub fn shared_slots(probes: &[Self]) -> Option<Vec<usize>> {
        if probes.len() < 2 { return None; }
        let mut seen = std::collections::BTreeMap::new();
        let mut slots = None;
        for (index, probe) in probes.iter().enumerate() {
            let Some(value) = probe.literal().and_then(|(v, _)| v.as_i64().ok().flatten()) else {
                continue;
            };
            let original = *seen.entry(value).or_insert(index);
            if original != index {
                slots.get_or_insert_with(|| (0..probes.len()).collect::<Vec<_>>())[index] = original;
            }
        }
        slots
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockPolicy {
    KeyShare,
    KeyShareNoWait,
    KeyShareSkipLocked,
    Share,
    ShareNoWait,
    ShareSkipLocked,
    NoKeyUpdate,
    NoKeyUpdateNoWait,
    NoKeyUpdateSkipLocked,
    Wait,
    NoWait,
    SkipLocked,
}

#[derive(Clone)]
pub enum RowBound {
    Constant(u64),
    Parameter(usize),
    Expression(Arc<PhysicalExpr>),
}

impl std::fmt::Display for RowBound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Constant(n) => write!(f, "{n}"),
            Self::Parameter(slot) => write!(f, "${}", slot + 1),
            Self::Expression(_) => write!(f, "(expression)"),
        }
    }
}

/// Row identity within a left-deep join. An inner input is addressed
/// by the number of outer links from the final join to the selected join.
#[derive(Clone, Copy, Default)]
pub enum LockSource {
    #[default]
    Base,
    Inner(usize),
}

/// The table to lock and its projected slots in declared key order.
pub struct RowMark {
    pub source: LockSource,
    pub slots: std::ops::Range<usize>,
}

#[derive(Clone, Debug)]
pub enum WindowInput {
    Column { slot: InputSlot, ignore_nulls: bool },
    Deferred { expression: Arc<PhysicalExpr>, ignore_nulls: bool },
}

#[derive(Clone, Debug)]
pub enum WindowValue {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile(InputSlot),
    Lag(InputSlot),
    Offset { value: WindowInput, offset: Option<InputSlot>, default: Option<WindowInput>, lead: bool },
    First(WindowInput),
    Last(WindowInput),
    Nth(WindowInput, InputSlot),
}

/// A predicate that cannot become true again within the current partition.
#[derive(Clone, Copy, Debug)]
pub struct WindowCondition {
    pub slot: InputSlot,
    pub operator: sql_types::postgres::Comparison,
    pub bound: i64,
    pub bound_first: bool,
}

/// Lower windows can stop computing their own results, but must supply
/// all input rows to later frames. Only the final window may discard rows.
#[derive(Default)]
pub struct WindowConditions {
    pub stop: Vec<WindowCondition>,
    pub pass_through: bool,
    pub recheck: Vec<WindowCondition>,
}

pub struct WindowFrame {
    pub unit: sql_types::query::FrameUnit,
    pub start: sql_types::query::FrameBound,
    pub end: sql_types::query::FrameBound,
    pub exclusion: sql_types::query::FrameExclusion,
    pub offsets: [Option<InputSlot>; 2],
    pub expressions: Vec<AggregateExpr>,
    pub outputs: Vec<InputSlot>,
}

pub enum GatherMode {
    Ranges,
    SingleCopy,
    /// Each entry corresponds to a child of the first Append. A whole
    /// branch has one owner. Shared scans have one range per worker.
    Partitions { workers: usize, owners: Vec<Option<usize>> },
}

pub struct RangeFunction {
    pub expression: Arc<PhysicalExpr>,
    pub width: usize,
}

impl RangeFunction {
    pub fn has_inputs(&self) -> bool {
        let mut found = false;
        self.expression.visit_inputs(&mut |_| found = true);
        found
    }
}

pub struct Operator<T, I> {
    pub output: Arc<RowLayout>,
    pub kind: OperatorKind<T, I>,
}

impl<T, I> Operator<T, I> {
    /// During optimization inputs may still be replaced or pruned. Freeze
    /// declarations only after the final physical shape has been chosen.
    pub fn draft(kind: OperatorKind<T, I>) -> Self {
        static EMPTY: std::sync::OnceLock<Arc<RowLayout>> = std::sync::OnceLock::new();
        Self { output: EMPTY.get_or_init(|| Arc::new(RowLayout::new(Vec::new()))).clone(), kind }
    }
}

pub enum OperatorKind<T, I> {
    OneRow,
    /// An optional inclusive split point divides the full signed key space.
    /// Empty keys concatenate streams, otherwise the worker runs are merged.
    Gather { input: Box<Operator<T, I>>, mode: GatherMode, leader_end: Option<i64>, splits: Vec<i64>, keys: Vec<SortKey> },
    Recursive {
        lookup: Option<(usize, usize)>,
        traversal: Option<Box<physical_expr::traversal::Traversal>>,
        input: Box<Operator<T, I>>,
        joined: Option<(usize, T)>,
        parent_width: usize,
        distinct: bool,
        predicates: Vec<Arc<PhysicalExpr>>,
        expressions: Vec<Arc<PhysicalExpr>>,
    },
    Sample {
        input: Box<Operator<T, I>>,
        block: bool,
        percent: Arc<PhysicalExpr>,
        seed: Option<Arc<PhysicalExpr>>,
    },
    BindOuter { input: Box<Operator<T, I>> },
    FunctionScan {
        /// A one-row projection for arguments containing subqueries.
        input: Option<Box<Operator<T, I>>>,
        functions: Vec<RangeFunction>,
        ordinality: bool,
    },
    /// VALUES with subplans. Each child computes a single row on demand.
    ValueRows { children: Vec<Operator<T, I>> },
    Append { children: Vec<Operator<T, I>> },
    MergeAppend {
        children: Box<[Operator<T, I>; 2]>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
    },
    Values { rows: Vec<ExpressionGroup> },
    /// Already evaluated row images from the statement's writer.
    Images { rows: Vec<Vec<ScalarValue>> },
    ScalarSubquery { input: Box<Operator<T, I>>, result_type: SqlType, replaces_minmax: bool },
    ScalarApply { outer: Box<Operator<T, I>>, probes: Vec<ScalarProbe<T, I>> },
    Scan { table: T, access: ScanAccess<I> },
    Filter { input: Box<Operator<T, I>>, predicates: ExpressionGroup },
    Projection { input: Box<Operator<T, I>>, expressions: Projection },
    ProjectSet { input: Box<Operator<T, I>>, targets: Vec<Arc<PhysicalExpr>> },
    Sort { input: Box<Operator<T, I>>, input_layout: Arc<RowLayout>, keys: Vec<SortKey>, presorted: usize, window_order: bool },
    SetOp {
        input: Box<Operator<T, I>>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
        operator: sql_types::query::SetOperator,
        hashed: bool,
    },
    Distinct { input: Box<Operator<T, I>>, input_layout: Arc<RowLayout>, keys: Vec<SortKey> },
    Aggregate {
        hashed: bool,
        input: Box<Operator<T, I>>,
        input_layout: Arc<RowLayout>,
        keys: Vec<SortKey>,
        sets: Vec<GroupingSet>,
        expressions: Vec<AggregateExpr>,
    },
    WindowAggregates {
        conditions: WindowConditions,
        input: Box<Operator<T, I>>,
        input_layout: Arc<RowLayout>,
        partition: Vec<SortKey>,
        peers: Vec<SortKey>,
        expressions: Vec<AggregateExpr>,
        outputs: Vec<InputSlot>,
    },
    WindowRows {
        conditions: WindowConditions,
        input: Box<Operator<T, I>>,
        input_layout: Arc<RowLayout>,
        partition: Vec<SortKey>,
        peers: Vec<SortKey>,
        outputs: Vec<(InputSlot, WindowValue)>,
        frame: Option<Box<WindowFrame>>,
    },
    LockRows { input: Box<Operator<T, I>>, marks: Box<[RowMark]>, policy: LockPolicy },
    Page {
        input: Box<Operator<T, I>>, count: RowBound, offset: Option<RowBound>,
        ties: Option<(Arc<RowLayout>, Vec<SortKey>)>,
    },
    Limit { input: Box<Operator<T, I>>, count: u64, offset: u64 },
    SubqueryFilter {
        outer: Box<Operator<T, I>>,
        inner: Inner<T, I>,
        predicates: ExpressionGroup,
        test: SubqueryTest,
        materialize: bool,
    },
    Join { outer: Box<Operator<T, I>>, inner: Inner<T, I>, method: JoinMethod, condition: JoinCondition<T, I> },
    IndexNestedLoopJoin(IndexNestedLoopJoin<T, I>),
}

/// A single executor invocation evaluates lazy slots, their filters and
/// their projection together. Only the outermost node owns that sample.
pub struct ScalarApplication<'a, T, I> {
    pub outer: &'a Operator<T, I>,
    pub probes: &'a [ScalarProbe<T, I>],
    pub filters: &'a [Arc<PhysicalExpr>],
    pub projection: Option<&'a Projection>,
}

impl<T, I> Operator<T, I> {
    pub fn subquery_filter(
        outer: Box<Self>, inner: Inner<T, I>, predicates: Vec<Arc<PhysicalExpr>>, test: SubqueryTest,
    ) -> Self {
        let materialize = matches!(inner, Inner::Query(_)) || test.materializes(predicates.len());
        let predicates = ExpressionGroup::predicates(predicates);
        Self::draft(OperatorKind::SubqueryFilter { outer, inner, predicates, test, materialize })
    }

    /// Predicate in the parent Filter that rechecks this bitmap scan.
    pub fn bitmap_recheck(&self) -> Option<usize> {
        match self {
            Self { kind: OperatorKind::Scan { access: ScanAccess::Secondary {
                key: IndexSearch::Tuple(TupleSearch {
                    heap: Some(HeapFetch::BitmapRecheck { predicate, .. }), ..
                }), ..
            }, .. }, .. } => Some(*predicate),
            Self { kind: OperatorKind::Scan { access: ScanAccess::BitmapOr(paths), .. }, .. } => match paths.first()?.1.heap {
                Some(HeapFetch::BitmapRecheck { predicate, .. }) => Some(predicate),
                _ => None,
            },
            _ => None,
        }
    }

    /// Resolve a row mark along the outer chain of its actual lock input.
    /// Execution and EXPLAIN must agree even after join reordering.
    pub fn locking_table(&self, mut source: LockSource) -> Option<&T> {
        let mut node = self;
        loop {
            while let Some(input) = node.unary_input() { node = input; }
            let (outer, inner) = match node {
                Operator { kind: OperatorKind::Scan { table, .. }, .. } if matches!(source, LockSource::Base) => return Some(table),
                Operator { kind: OperatorKind::SubqueryFilter { outer, .. }, .. }
                | Operator { kind: OperatorKind::ScalarApply { outer, .. }, .. } => {
                    node = outer;
                    continue;
                }
                Operator { kind: OperatorKind::Join { outer, inner, .. }, .. } => (outer, match inner {
                    Inner::Table(table) => Some(table),
                    Inner::Query(_) => None,
                }),
                Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => (&join.outer, Some(&join.inner.table)),
                _ => return None,
            };
            match source {
                LockSource::Base => {}
                LockSource::Inner(0) => return inner,
                LockSource::Inner(n) => source = LockSource::Inner(n - 1),
            }
            node = outer;
        }
    }

    pub fn scalar_application(&self) -> Option<ScalarApplication<'_, T, I>> {
        let (applied, projection) = match self {
            Self { kind: OperatorKind::Projection { input, expressions }, .. } => (&**input, Some(expressions)),
            _ => (self, None),
        };
        let (applied, filters) = match applied {
            Self { kind: OperatorKind::Filter { input, predicates }, .. } => (&**input, predicates.as_slice()),
            _ => (applied, &[][..]),
        };
        let Self { kind: OperatorKind::ScalarApply { outer, probes }, .. } = applied else { return None };
        Some(ScalarApplication { outer, probes, filters, projection })
    }

    fn scan_comparison(&self) -> Option<(&PhysicalExpr, &PhysicalExpr, usize)> {
        use physical_expr::PhysicalExprKind as Kind;
        use sql_types::postgres::routines::Volatility;
        let Self { kind: OperatorKind::Filter { input, predicates }, .. } = self else { return None };
        let Self { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else { return None };
        if !matches!(input.as_ref(), Self { kind: OperatorKind::Scan { .. }, .. }) { return None; }
        let (a, b) = match predicates.first()?.kind() {
            Kind::Call { arguments, function, volatility: Volatility::Immutable, .. }
                if function.row_function().is_none() && function.is_comparison() && arguments.len() == 2 =>
                (&arguments[0], &arguments[1]),
            Kind::NativeCompare(_, _, a, b) => (a,b),
            _ => return None,
        };
        Some((a, b, predicates.len()))
    }

    /// A comparison with a literal can be tested before opening a
    /// correlated scan if its input slot belongs to the outer row.
    pub fn comparison_slot(&self) -> Option<InputSlot> {
        use physical_expr::PhysicalExprKind as Kind;
        let (a, b, 1) = self.scan_comparison()? else { return None };
        match (a.kind(), b.kind()) {
            (Kind::Constant(_), _) => b.input_slot(),
            (_, Kind::Constant(_)) => a.input_slot(),
            _ => None,
        }
    }

    /// A leading immutable comparison of two parameters is fixed for
    /// this invocation, even when a second predicate needs scan columns.
    pub fn parameter_comparison(&self) -> Option<InputSlot> {
        let (a, b, count) = self.scan_comparison()?;
        if count < 2 || !a.result_type().is_signed_integer() || !b.result_type().is_signed_integer() {
            return None;
        }
        Some(InputSlot(a.input_slot()?.0.max(b.input_slot()?.0)))
    }

    /// An outer tuple is fixed for the lifetime of the inner scan. Test
    /// its nullable slots once, including values from null-extended rows.
    pub fn outer_null_test(&self) -> Option<(InputSlot, bool)> {
        use physical_expr::PhysicalExprKind::{IsNull, IsNotNull};
        let Self { kind: OperatorKind::Filter { input, predicates }, .. } = self else { return None };
        let Self { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else { return None };
        if !matches!(input.as_ref(), Self { kind: OperatorKind::Scan { .. }, .. }) { return None; }
        let [test] = predicates.as_slice() else { return None };
        match test.kind() {
            IsNull(value) => Some((value.input_slot()?, false)),
            IsNotNull(value) => Some((value.input_slot()?, true)),
            _ => None,
        }
    }

    /// An Append arm can run directly on a worker snapshot if all of
    /// its outputs are unmodified slots of a full scan.
    pub fn forwarded_scan(&self) -> Option<(&T, Vec<usize>)> {
        let Self { kind: OperatorKind::Projection { input, expressions: Projection::Expressions { items, .. } }, .. } = self else {
            return None;
        };
        let Self { kind: OperatorKind::Scan { table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) }, .. } =
            &**input else { return None };
        let slots = items.iter().map(|item| match item {
            ProjectionItem::Forward(slot) => Some(slot.0),
            _ => None,
        }).collect::<Option<_>>()?;
        Some((table, slots))
    }

    /// A counted hash join has no payload and the build projects just
    /// its key. Range workers can read it directly only for plain heaps.
    pub fn counted_scans(&self) -> Option<(&T, InputSlot, &T, InputSlot)> {
        let Self { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(build),
            method: JoinMethod::CountedHash { probe },
            condition,
        }, .. } = self else { return None };
        if condition.output != JoinOutput::Matches || condition.left_nulls.is_some()
            || condition.lateral || !condition.on_probes.is_empty() || !condition.predicates.is_empty()
            || condition.parent_width != 0 || condition.reuse != InnerReuse::Scan {
            return None;
        }
        let Self { kind: OperatorKind::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        }, .. } = &**outer else { return None };
        let (inner, columns) = build.root.forwarded_scan()?;
        let [key] = columns.as_slice() else { return None };
        Some((table, *probe, inner, InputSlot(*key)))
    }

    pub fn scan_slots(&self) -> Option<Vec<usize>> {
        scan_slots(self)
    }

    /// A direct function depending on preceding input slots is opened
    /// once per probe instead of preparing an independent row buffer.
    pub fn parameterized_function(&self) -> Option<(&[RangeFunction], bool)> {
        let Self { kind: OperatorKind::FunctionScan {
            input: None,
            functions,
            ordinality,
        }, .. } = self
        else {
            return None;
        };
        functions
            .iter()
            .any(RangeFunction::has_inputs)
            .then_some((functions, *ordinality))
    }

    pub fn unary_input(&self) -> Option<&Self> {
        match self {
            Self { kind: OperatorKind::Gather { input, .. }, .. }
            | Self { kind: OperatorKind::Recursive { input, .. }, .. }
            | Self { kind: OperatorKind::Sample { input, .. }, .. }
            | Self { kind: OperatorKind::BindOuter { input }, .. }
            | Self { kind: OperatorKind::Filter { input, .. }, .. }
            | Self { kind: OperatorKind::Projection { input, .. }, .. }
            | Self { kind: OperatorKind::ProjectSet { input, .. }, .. }
            | Self { kind: OperatorKind::Sort { input, .. }, .. }
            | Self { kind: OperatorKind::SetOp { input, .. }, .. }
            | Self { kind: OperatorKind::Distinct { input, .. }, .. }
            | Self { kind: OperatorKind::Aggregate { input, .. }, .. }
            | Self { kind: OperatorKind::LockRows { input, .. }, .. }
            | Self { kind: OperatorKind::Page { input, .. }, .. }
            | Self { kind: OperatorKind::Limit { input, .. }, .. }
            | Self { kind: OperatorKind::ScalarSubquery { input, .. }, .. }
            | Self { kind: OperatorKind::WindowAggregates { input, .. }, .. }
            | Self { kind: OperatorKind::WindowRows { input, .. }, .. } => Some(input),
            Self { kind: OperatorKind::FunctionScan { input, .. }, .. } => input.as_deref(),
            Self { kind: OperatorKind::ValueRows { .. }, .. }
            | Self { kind: OperatorKind::Append { .. }, .. }
            | Self { kind: OperatorKind::MergeAppend { .. }, .. }
            | Self { kind: OperatorKind::ScalarApply { .. }, .. }
            | Self { kind: OperatorKind::OneRow, .. }
            | Self { kind: OperatorKind::Images { .. }, .. }
            | Self { kind: OperatorKind::Values { .. }, .. }
            | Self { kind: OperatorKind::Scan { .. }, .. }
            | Self { kind: OperatorKind::IndexNestedLoopJoin(_), .. }
            | Self { kind: OperatorKind::Join { .. }, .. }
            | Self { kind: OperatorKind::SubqueryFilter { .. }, .. } => None,
        }
    }
}



// Only the projection nearest the scan and filters below it name table slots.
// A blocking operator or join in between needs the complete input layout.
pub fn scan_slots<T, I>(node: &crate::Operator<T, I>) -> Option<Vec<usize>> {
    selected_slots(node, SlotSource::Scan)
}

/// Only used to select Arrow writers after binding. Never change the
/// reader's row layout based on these indices.
pub fn projected_columns<T, I>(node: &crate::Operator<T, I>) -> Option<Vec<usize>> {
    selected_slots(node, SlotSource::BoundScan)
}

/// The outer prefix consumed by the projection and filters directly
/// above a binding. Other consumers still see the complete binding.
pub fn projected_outer_columns<T, I>(node: &crate::Operator<T, I>) -> Option<Vec<usize>> {
    selected_slots(node, SlotSource::Outer)
}

enum SlotSource {
    Scan,
    BoundScan,
    Outer,
}

fn selected_slots<T, I>(mut node: &crate::Operator<T, I>, source: SlotSource) -> Option<Vec<usize>> {
    let mut selected = None;
    loop {
        match node {
            Operator { kind: OperatorKind::Projection { expressions, .. }, .. } => {
                let mut slots = Vec::new();
                match expressions {
                    Projection::Prefix(width) => slots.extend(0..*width),
                    Projection::Expressions { items, .. } => {
                        for item in items {
                            match item {
                                ProjectionItem::Forward(slot) => slots.push(slot.0),
                                ProjectionItem::Constant(..) => (),
                                ProjectionItem::Compute { expr, .. } => {
                                    expr.visit_inputs(&mut |slot| slots.push(slot.0));
                                }
                            }
                        }
                    }
                }
                selected = Some(slots);
            }
            Operator { kind: OperatorKind::Filter { predicates, .. }, .. } => {
                if let Some(slots) = &mut selected {
                    for expr in predicates {
                        expr.visit_inputs(&mut |slot| slots.push(slot.0));
                    }
                }
            }
            Operator { kind: OperatorKind::BindOuter { input }, .. } if !matches!(source, SlotSource::Scan) => {
                // The binding prepends outer constants. The underlying
                // table uses only the suffix, numbered from zero.
                let prefix = node.output.len().checked_sub(input.output.len())?;
                if matches!(source, SlotSource::Outer) {
                    let mut slots = selected?;
                    slots.retain(|&slot| slot < prefix);
                    slots.sort_unstable();
                    slots.dedup();
                    return Some(slots);
                }
                if let Some(slots) = &mut selected {
                    slots.retain_mut(|slot| {
                        if *slot < prefix { return false; }
                        *slot -= prefix;
                        true
                    });
                }
            }
            Operator { kind: OperatorKind::Scan { .. }, .. } | Operator { kind: OperatorKind::Append { .. }, .. } => {
                let mut slots = selected?;
                slots.sort_unstable();
                slots.dedup();
                return Some(slots);
            }
            Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => return scan_slots(&join.outer),
            _ => selected = None,
        }
        node = node.unary_input()?;
    }
}

/// A strict built-in comparison of two signed integer slots can be
/// evaluated before constructing a joined tuple. Keep casts, user
/// operators and null-safe equality on the expression evaluator.
pub fn integer_slot_comparison(
    expr: &PhysicalExpr,
) -> Option<(sql_types::postgres::Comparison, InputSlot, InputSlot)> {
    use sql_types::{postgres::{Comparison, routines::Volatility}, Oid};
    let (comparison, left, right) = match expr.kind() {
        PhysicalExprKind::NativeCompare(op, _, left, right) => (*op, left, right),
        PhysicalExprKind::Call { function, arguments, volatility: Volatility::Immutable, .. }
            if function.is_strict() => {
                let [left, right] = arguments.as_ref() else { return None };
                (function.comparison()?, left, right)
            }
        _ => return None,
    };
    let integer = |e: &PhysicalExpr| matches!(e.result_type().builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8));
    if comparison == Comparison::NullSafeEq || !integer(left) || !integer(right) {
        return None;
    }
    Some((comparison, left.input_slot()?, right.input_slot()?))
}

pub fn simple_predicate(expr: &PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    let operand = |e: &PhysicalExpr| matches!(e.kind(), Input(_) | Constant(_));
    match expr.kind() {
        Input(_) | Constant(_) => true,
        NativeCompare(_, _, l, r) => operand(l) && operand(r),
        IsNull(e) | IsNotNull(e) => operand(e),
        Truth(e) | Not(e) => simple_predicate(e),
        And(args) | Or(args) => args.iter().all(|arg| simple_predicate(arg)),
        _ => false,
    }
}
