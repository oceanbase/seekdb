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

//! Authorized storage handles, statistics and statement settings available
//! to the physical planner. No executor or SQL session dependency.

use super::builder::PlanBuildError;
use crate::Unsupported;
use catalog_types::FulltextIndex;
use physical_plan::{Inner, Operator};
use query::{RelationIndex, RelationRef};
use physical_expr::InputSlot;

#[derive(Clone, Default)]
pub struct ColumnOrigin {
    pub schema: Vec<u8>,
    pub alias: Vec<u8>,
    pub table: Vec<u8>,
    /// Single signed integer usable by integer access paths.
    pub primary_key: Option<u64>,
    /// Complete storage key in declared order, including hidden locators.
    pub row_key: Vec<(u64, sql_types::SqlType)>,
}

pub struct OrderedIndex<I> {
    pub storage: I,
    pub positions: Vec<usize>,
    pub fetch_heap: bool,
}

pub enum ColumnOrigins {
    SingleTable(ColumnOrigin),
    Relations(Vec<ColumnOrigin>),
}

impl ColumnOrigins {
    pub fn get(&self, relation: Option<RelationIndex>) -> Option<&ColumnOrigin> {
        match self {
            Self::SingleTable(origin) => Some(origin),
            Self::Relations(origins) => relation.and_then(|RelationIndex(id)| origins.get(id)),
        }
    }
}

#[derive(Clone)]
pub struct ScanTable<T> {
    pub columns: Vec<catalog_types::Column>,
    pub handle: T,
    pub slots: Vec<u64>,
    pub origin: ColumnOrigin,
    pub ordinary: bool,
    pub fulltext: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JoinMethods {
    pub partitionwise: bool,
    pub nested_loop: bool,
    pub materialize: bool,
    pub hash: bool,
    pub parallel_hash: bool,
    pub merge: bool,
}

impl Default for JoinMethods {
    fn default() -> Self {
        Self {
            partitionwise: false,
            nested_loop: true,
            materialize: true,
            hash: true,
            parallel_hash: true,
            merge: true,
        }
    }
}

/// Independent cursor bindings for the three sides of a self join
/// within one range partition, in ascending partition order.
pub struct JoinPartition<T, I> {
    pub keys: T,
    pub left: T,
    pub right: T,
    pub key_index: I,
    pub left_index: I,
    pub right_index: I,
    pub rows: f32,
}

pub struct ExtremumPath<T, I> {
    pub table: T,
    pub index: I,
    pub descending: bool,
    pub nulls_first: bool,
}

pub struct PartitionParallelism {
    pub workers: usize,
    pub parallel_append: bool,
    pub setup: f32,
    pub transfer: f32,
    pub scan_workers: Vec<usize>,
}

pub struct ParallelScan {
    /// Estimated rows in the whole relation before dividing it into ranges.
    pub estimated_rows: f64,
    pub leader_end: Option<i64>,
    pub splits: Vec<i64>,
}

/// Record the origin of a projected target. Layout identity and the destination slot
/// identify the output even when several calls share a transition.
pub enum TargetOrigin {
    Window(Option<Vec<u8>>),
    Aggregate {
        filter: Option<InputSlot>,
        star: bool,
        order: Option<Vec<physical_plan::SortKey>>,
    },
}

pub type TargetObserver = std::rc::Rc<
    dyn Fn(&std::sync::Arc<sql_types::RowLayout>, InputSlot, sql_types::Oid, TargetOrigin),
>;

/// Metadata lookups borrow the statement snapshot. Taking or discarding
/// a table consumes its previously authorized binding exactly once.
pub trait PlanCatalog {
    fn join_search(&self) -> Option<super::join::Search>;
    fn security_barrier(&self, view: sql_types::Oid) -> Result<bool, Self::Error>;
    fn has_probe_index(
        &self,
        table: sql_types::Oid,
        column: &query::Var,
    ) -> Result<bool, Self::Error>;
    fn scalar_selectivity(
        &self,
        table: &RelationRef<'_>,
        via: Option<sql_types::Oid>,
        operator: sql_types::Oid,
        expression: &query::Expr,
        limit: i64,
    ) -> Result<Option<f64>, Self::Error>;
    fn constant_integer(&self, expression: &query::Expr) -> Option<i64>;

    fn discard(&mut self, source: &RelationRef<'_>) -> Result<(), Self::Error>;
    fn catalog_index(
        &self,
        table: &Self::Table,
        key: super::CatalogKey,
        slots: &[usize],
    ) -> Result<Option<Self::Index>, Self::Error>;
    fn debug_worker(&self, root: &Operator<Self::Table, Self::Index>) -> bool;

    fn retain_probe_layouts(&self) -> bool {
        false
    }
    fn target_observer(&self) -> Option<TargetObserver> {
        None
    }

    fn observe_work_table(
        &mut self,
        _key: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _work: &crate::WorkTable<'_>,
        _columns: &[query::TargetEntry<'_>],
    ) {
    }

    fn observe_function(
        &mut self,
        _function: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _argument: &query::Expr,
        _alias: &[u8],
        _columns: &[Vec<u8>],
    ) {
    }

    fn rebind_function(
        &mut self,
        _old: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _new: &std::sync::Arc<physical_expr::PhysicalExpr>,
    ) {
    }

    /// Report the completed block after all its subplans.
    fn observe_root(&mut self, _replaced_aggregate: bool) {}

    /// A false gate can replace an entire physical join, leaving only its layout.
    fn observe_empty_join(
        &mut self,
        _gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        _input: &Operator<Self::Table, Self::Index>,
        _lateral: Option<&physical_plan::Projection>,
    ) {
    }

    /// A pruned group keeps the input layout, but loses the projection
    /// that identifies its grouping keys and aggregate arguments.
    fn observe_empty_group(
        &mut self,
        _layout: &std::sync::Arc<sql_types::RowLayout>,
        _input: &Operator<Self::Table, Self::Index>,
    ) {
    }

    /// The inline input is still identifiable here, before the parent
    /// projection consumes it. Ordinary planning retains no extra state.
    fn observe_inline(
        &mut self,
        _origin: &ColumnOrigin,
        _input: &Inner<Self::Table, Self::Index>,
        _columns: &[query::TargetEntry<'_>],
        _aliases: &[std::borrow::Cow<'_, [u8]>],
    ) {
    }
    fn comparison_function(
        &self,
        _oid: sql_types::Oid,
    ) -> Result<Option<std::sync::Arc<query::SqlFunction>>, Self::Error> {
        Ok(None)
    }
    fn parallel_aggregate_index(
        &self,
        _table: &Self::Table,
        _slot: usize,
        _scan: &mut ParallelScan,
    ) -> Result<Option<Self::Index>, Self::Error> {
        Ok(None)
    }
    fn parallel_index_range(
        &self, _table: &Self::Table, _index: &Self::Index, _lower: i64, _upper: i64, _slots: &[usize],
    ) -> Result<Option<ParallelScan>, Self::Error> {
        Ok(None)
    }
    fn parallel_scan(
        &self,
        _table: &Self::Table,
        _index: bool,
        _first: bool,
        _branches: usize,
    ) -> Result<Option<ParallelScan>, Self::Error> {
        Ok(None)
    }
    fn parallel_safe(&self, _oid: sql_types::Oid) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn is_working_table(&self, _: &Self::Table) -> bool {
        false
    }
    /// A policy or a computed column may evaluate expressions on rows a
    /// short-circuiting probe would never read. Require a plain scan.
    fn can_prefilter_scan(&self, _: &Self::Table) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// Row marks identify their source by its position in the join tree.
    fn locks_rows(&self) -> bool {
        false
    }
    fn can_reorder_scan(&self, _: &RelationRef<'_>) -> bool {
        false
    }
    fn join_methods(&self) -> JoinMethods {
        JoinMethods::default()
    }
    fn hashable_record(&self, _: sql_types::Oid) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn foreign_join(
        &self,
        _: &RelationRef<'_>,
        _: &RelationRef<'_>,
        _: &[(u64, u64)],
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn strict_join_columns(&self, _: &RelationRef<'_>, _: &[u64]) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn scan_slot(&self, _: &RelationRef<'_>, _: u64) -> Option<usize> {
        None
    }
    fn strict_join_key(&self, _: &RelationRef<'_>, _: u64) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn grouping_key(
        &self,
        _: &RelationRef<'_>,
        _: &[u64],
    ) -> Result<Option<Vec<u64>>, Self::Error> {
        Ok(None)
    }
    fn estimated_payload(&self, _: &RelationRef<'_>) -> Result<i64, Self::Error> {
        Ok(0)
    }
    fn estimated_join_keys(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn nonnull_fraction(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn estimated_groups(&self, _: &RelationRef<'_>, _: u64) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    /// Input slots before projection, including hidden attributes.
    fn scan_layout(&self, _: &RelationRef<'_>) -> Option<Vec<sql_types::ColumnDesc>> {
        None
    }
    fn scan_width(&self, _: &RelationRef<'_>) -> Option<usize> {
        None
    }
    // Use catalog statistics only when the decision needs a measured
    // heap size. The generic estimate can depend on unconsumed handles.
    fn analyzed_rows(&self, table: &RelationRef<'_>) -> Result<Option<f32>, Self::Error> {
        self.estimated_rows(table)
    }
    /// A hard bound on the statement snapshot for builds that cannot spill.
    fn rows_at_most(&self, _: &RelationRef<'_>, _: usize) -> bool {
        false
    }
    fn estimated_rows(&self, _: &RelationRef<'_>) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    fn product_rows(&self, table: &RelationRef<'_>) -> Result<Option<f32>, Self::Error> {
        self.estimated_rows(table)
    }
    fn required_input(&self, _table: &Self::Table, _slot: usize) -> Result<bool, Self::Error> {
        Ok(false)
    }
    fn record_equality_index(
        &self,
        _table: &Self::Table,
        _slot: usize,
    ) -> Result<Option<(Self::Index, Vec<sql_types::SqlType>)>, Self::Error> {
        Ok(None)
    }
    /// Integer key scan for a positive test where an absent key and
    /// UNKNOWN have identical effects. NULL entries need not be present.
    fn partial_join_index(
        &self,
        _table: &Self::Table,
        _key: u64,
        _filters: &[query::Predicate],
    ) -> Result<Option<(Self::Index, physical_plan::IndexSearch)>, Self::Error> {
        Ok(None)
    }
    fn positive_key_index(
        &self,
        _table: &Self::Table,
        _slot: usize,
    ) -> Result<Option<Self::Index>, Self::Error> {
        Ok(None)
    }
    fn covering_index(
        &self,
        table: &Self::Table,
        keys: &[u64],
        required: &[u64],
    ) -> Result<Option<OrderedIndex<Self::Index>>, Self::Error> {
        self.distinct_index(table, keys, required)
    }
    /// Only for strict comparisons. A nullable unique index may omit NULLs.
    fn strict_point_index(
        &self,
        table: &Self::Table,
        key: u64,
    ) -> Result<Option<OrderedIndex<Self::Index>>, Self::Error> {
        self.covering_index(table, &[key], &[key])
    }
    fn probe_partitions(
        &self,
        _: &Self::Table,
        _: &Self::Table,
    ) -> Result<Vec<(Self::Table, Self::Table, f32)>, Self::Error> {
        Ok(Vec::new())
    }
    fn covering_scans_enabled(&self) -> bool {
        false
    }
    /// Resolve a physical scan slot before a lateral projection.
    fn stored_column(
        &self,
        _table: &Self::Table,
        _slot: usize,
    ) -> Result<Option<u64>, Self::Error> {
        Ok(None)
    }
    /// Recover the parent only for a complete ordered set of leaf scans.
    fn complete_parent(
        &self,
        _leaves: &[&Self::Table],
    ) -> Result<Option<Self::Table>, Self::Error> {
        Ok(None)
    }
    fn leaf_covering_index(
        &self,
        _table: &Self::Table,
        _keys: &[u64],
    ) -> Result<Option<OrderedIndex<Self::Index>>, Self::Error> {
        Ok(None)
    }
    /// Non-null distinct values and a point index of one selected leaf.
    fn leaf_key(
        &self,
        _table: &Self::Table,
        _column: u64,
    ) -> Result<(Option<f32>, Option<Self::Index>), Self::Error> {
        Ok((None, None))
    }
    /// Corresponding leaf scans with matching key types and bounds.
    fn expression_partitions(
        &self,
        _tables: [&Self::Table; 2],
        _expressions: &[[&query::Expr; 2]],
    ) -> Result<Vec<[(Self::Table, f32); 2]>, Self::Error> {
        Ok(Vec::new())
    }
    fn leaf_frequencies(&self, _: &Self::Table, _: u64) -> Result<Vec<(i64, f32)>, Self::Error> {
        Ok(vec![])
    }
    fn leaf_fraction(
        &self,
        _: &Self::Table,
        _: u64,
        _: &[(i64, i64)],
    ) -> Result<Option<f32>, Self::Error> {
        Ok(None)
    }
    /// Ordered, inclusive intervals for a native integer partition key.
    fn integer_leaf_ranges(&self, _: &Self::Table, _: u64) -> Result<Vec<(i64, i64)>, Self::Error> {
        Ok(Vec::new())
    }
    /// Position of a single selected leaf in its parent's partition map.
    fn partition_slot(&self, _: &Self::Table) -> Result<Option<usize>, Self::Error> {
        Ok(None)
    }
    fn join_subtrees(
        &self,
        _tables: [&Self::Table; 2],
        _keys: &[[u64; 2]],
        _filters: [&[query::Predicate]; 2],
        _bounds: Option<query::PartitionJoinBounds>,
    ) -> Result<Vec<[Vec<(Self::Table, f32)>; 2]>, Self::Error> {
        Ok(Vec::new())
    }
    fn aligned_partitions(
        &self,
        _tables: [&Self::Table; 2],
        _columns: [u64; 2],
        _keys: std::ops::RangeInclusive<i64>,
    ) -> Result<Vec<[(Self::Table, f32); 2]>, Self::Error> {
        Ok(Vec::new())
    }
    fn join_partitions(
        &self,
        _tables: [&Self::Table; 3],
        _columns: [u64; 3],
    ) -> Result<Vec<JoinPartition<Self::Table, Self::Index>>, Self::Error> {
        Ok(Vec::new())
    }
    fn partition_aggregation_enabled(&self) -> bool {
        false
    }
    fn partition_parallelism(
        &self,
        _: &Self::Table,
        _: &[Vec<(Self::Table, f32)>],
    ) -> Result<Option<PartitionParallelism>, Self::Error> {
        Ok(None)
    }
    fn grouping_partitions(
        &self,
        _: &Self::Table,
        _: &[query::Expr],
    ) -> Result<Option<Vec<Vec<(Self::Table, f32)>>>, Self::Error> {
        Ok(None)
    }
    fn aggregation_partitions(
        &self,
        _table: &Self::Table,
    ) -> Result<Vec<(Self::Table, f32)>, Self::Error> {
        Ok(Vec::new())
    }
    /// A separate scan handle for each selected leaf, paired with an
    /// ascending, NULLS LAST index on the requested expression if available.
    fn extremum_leaves(
        &self,
        _table: &Self::Table,
        _column: u64,
    ) -> Result<Vec<ExtremumPath<Self::Table, Self::Index>>, Self::Error> {
        Ok(Vec::new())
    }
    /// All selected partitions must have an index path. An empty result
    /// leaves the parent scan intact, including its pruning decisions.
    fn ordered_partitions(
        &self,
        _table: &Self::Table,
        _keys: &[u64],
        _required: &[u64],
    ) -> Result<Vec<(Self::Table, OrderedIndex<Self::Index>)>, Self::Error> {
        Ok(Vec::new())
    }
    fn ordered_leaves(
        &self,
        _table: &Self::Table,
        _key: &query::Expr,
    ) -> Result<Vec<(Self::Table, Option<Self::Index>)>, Self::Error> {
        Ok(Vec::new())
    }
    fn parameter_index(
        &self,
        _table: &Self::Table,
        _key: &query::Expr,
    ) -> Result<Option<(Self::Index, usize)>, Self::Error> {
        Ok(None)
    }
    fn distinct_index(
        &self,
        _table: &Self::Table,
        _keys: &[u64],
        _required: &[u64],
    ) -> Result<Option<OrderedIndex<Self::Index>>, Self::Error> {
        Ok(None)
    }
    fn sort_enabled(&self) -> bool {
        true
    }
    fn seqscan_enabled(&self) -> bool {
        true
    }
    fn random_page_cost(&self) -> f64;
    /// Memory needed by the executor's integer hash chains and retained build rows.
    fn single_key_build_bytes(&self, rows: usize) -> f64;
    fn memoize_enabled(&self) -> bool {
        true
    }
    fn work_mem_bytes(&self) -> Option<usize> {
        None
    }
    fn presorted_aggregate_enabled(&self) -> bool {
        true
    }
    fn incremental_sort_enabled(&self) -> bool {
        true
    }
    fn eager_aggregate_enabled(&self) -> bool {
        true
    }
    fn hash_aggregation_enabled(&self) -> bool {
        true
    }
    fn full_bitmap_index(&self, _: &Self::Table) -> Result<Option<Self::Index>, Self::Error> {
        Ok(None)
    }
    fn bitmap_key(
        &self,
        _: &Self::Table,
        _: u64,
        _range: bool,
    ) -> Result<Option<Self::Index>, Self::Error> {
        Ok(None)
    }
    fn index_scans_enabled(&self) -> bool {
        true
    }
    /// Non-partial tuple index with a direct leading key, and whether
    /// heap locators may be collected into a bitmap.
    fn parameter_prefix(&self, _: &Self::Table, _: u64) -> Result<Option<(Self::Index, bool)>, Self::Error> {
        Ok(None)
    }
    type Table;
    type Index;
    type Error: From<Unsupported> + From<PlanBuildError>;

    fn function_type(&self, oid: sql_types::Oid) -> Result<sql_types::SqlType, Self::Error>;
    fn routine_support(&self, _oid: sql_types::Oid) -> Result<sql_types::Oid, Self::Error> {
        Ok(sql_types::Oid::INVALID)
    }
    fn user_aggregate(
        &self,
        _oid: sql_types::Oid,
        _inputs: &[sql_types::SqlType],
        _moving: bool,
    ) -> Result<std::sync::Arc<physical_plan::Transition>, Self::Error> {
        Err(Unsupported.into())
    }
    fn aggregate(
        &self,
        function: query::ProcedureRef,
    ) -> Result<sql_types::postgres::routines::AggregateDefinition, Self::Error>;
    fn take_table(
        &mut self,
        source: &RelationRef<'_>,
        filter: &[query::Predicate],
    ) -> Result<ScanTable<Self::Table>, Self::Error>;
    fn require_base(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    /// Only a plain read may drop an index-guaranteed filter. In this
    /// case output lists every column used above the filter.
    fn tuple_index(
        &mut self,
        table: &Self::Table,
        filter: &mut Vec<query::Predicate>,
        output: Option<&[u64]>,
        order: &[u64],
        bounded: bool,
    ) -> Result<Option<(Self::Index, physical_plan::TupleSearch)>, Self::Error>;
    fn index<V>(
        &mut self,
        table: &Self::Table,
        allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64, bool) -> Option<V>,
    ) -> Result<Option<(Self::Index, V)>, Self::Error>;
}
