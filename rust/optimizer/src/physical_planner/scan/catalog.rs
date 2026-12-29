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

//! An authorized input can supply several paths. Prepare it once on the
//! statement snapshot and read only metadata while enumerating alternatives.

use crate::ScanBinding;
use query::Predicate;
use sql_types::Oid;

pub struct ScanMetadata<'a> {
    pub primary: Option<u64>,
    pub row_key: &'a [u64],
    pub columns: &'a [catalog_types::Column],
    pub column_ids: &'a [u64],
    pub ordinary: bool,
    pub fulltext: bool,
}

pub struct OrderedIndex {
    pub index: Oid,
    pub positions: Vec<usize>,
    pub fetch_heap: bool,
}

pub trait AccessCatalog {
    type AccessError;

    fn prepare_access(
        &mut self,
        source: &ScanBinding<'_>,
        predicates: &[Predicate],
    ) -> Result<(), Self::AccessError>;
    fn scan_metadata(
        &self,
        source: &ScanBinding<'_>,
    ) -> Result<ScanMetadata<'_>, Self::AccessError>;
    fn parallel_safe(&self, oid: Oid) -> Result<bool, Self::AccessError>;
    fn parallel_aggregate_access(&self,source:&ScanBinding<'_>,column:u64,scan:&mut super::ParallelScan)
        ->Result<Option<Oid>,Self::AccessError>;
    fn parallel_access(
        &self,
        source: &ScanBinding<'_>,
        index: bool,
        first: bool,
        branches: usize,
    ) -> Result<Option<super::ParallelScan>, Self::AccessError>;
    fn catalog_access(&self, source:&ScanBinding<'_>, key:crate::physical_planner::join::catalog::CatalogKey, columns:&[u64])
        ->Result<Option<Oid>,Self::AccessError>;
    fn join_groups(&self,tables:[&ScanBinding<'_>;2],keys:&[[u64;2]],filters:[&[Predicate];2],bounds:Option<query::PartitionJoinBounds>)
        ->Result<crate::physical_planner::partition::LeafGroups,Self::AccessError>;
    fn aligned_leaves(&self,tables:[&ScanBinding<'_>;2],keys:crate::physical_planner::partition::Keys<'_>,bounds:std::ops::RangeInclusive<i64>)
        ->Result<Vec<crate::physical_planner::partition::Leaves>,Self::AccessError>;
    fn leaf_fraction(&self,table:&ScanBinding<'_>,position:usize,column:u64,ranges:&[(i64,i64)])
        ->Result<Option<f32>,Self::AccessError>;
    fn covering_scans_enabled(&self)->bool;
    fn leaf_covering(&self,table:&ScanBinding<'_>,position:usize,keys:&[u64])
        ->Result<Option<OrderedIndex>,Self::AccessError>;
    fn ordered_leaves(&self,table:&ScanBinding<'_>,key:&query::Expr)
        ->Result<Vec<(usize,Option<Oid>)>,Self::AccessError>;
    fn leaf_bitmap(&self,table:&ScanBinding<'_>,position:usize,key:u64,range:bool)
        ->Result<Option<Oid>,Self::AccessError>;
    fn leaf_parameter(&self,table:&ScanBinding<'_>,position:usize,key:&query::Expr)
        ->Result<Option<Oid>,Self::AccessError>;
    fn leaf_statistics(&self,table:&ScanBinding<'_>,position:usize,column:u64)
        ->Result<(Option<f32>,Option<Oid>),Self::AccessError>;
    fn leaf_frequencies(&self,table:&ScanBinding<'_>,position:usize,column:u64)
        ->Result<Vec<(i64,f32)>,Self::AccessError>;
    fn join_leaves(&self, tables:[&ScanBinding<'_>;2], keys:[u64;2], inner:&query::Expr, ordered:bool)
        ->Result<Vec<crate::physical_planner::join::fractional::Leaf>,Self::AccessError>;
    fn probe_leaves(
        &self,outer:&ScanBinding<'_>,inner:&ScanBinding<'_>
    )->Result<Vec<(usize,f32)>,Self::AccessError>;
    fn null_partitions(&self, source: &ScanBinding<'_>, column: &query::Expr) -> Result<Vec<usize>, Self::AccessError>;
    fn record_access(&self,source:&ScanBinding<'_>,column:u64)
        ->Result<Option<(Oid,Vec<sql_types::SqlType>)>,Self::AccessError>;
    fn strict_lookup(&self,source:&ScanBinding<'_>,column:u64)
        ->Result<Option<Oid>,Self::AccessError>;
    fn strict_point_access(&self,source:&ScanBinding<'_>,column:u64)
        -> Result<Option<Oid>,Self::AccessError>;
    fn partial_access(&self,source:&ScanBinding<'_>,column:u64,filters:&[Predicate])
        ->Result<Option<(Oid,crate::physical_planner::join::projection::group::Bound)>,Self::AccessError>;
    fn positive_access(&self, source:&ScanBinding<'_>, column:u64)
        ->Result<Option<Oid>, Self::AccessError>;
    fn parameter_access(&self, source: &ScanBinding<'_>, key: &query::Expr)
        -> Result<Option<(Oid, usize)>, Self::AccessError>;
    fn pair_indexes(
        &self,
        sources: [&ScanBinding<'_>; 3],
        columns: [u64; 3],
    ) -> Result<Vec<crate::physical_planner::membership::PartitionIndex>, Self::AccessError>;
    fn bitmap_access(
        &self,
        source: &ScanBinding<'_>,
        column: u64,
    ) -> Result<Option<Oid>, Self::AccessError>{
        self.bitmap_path(source,column,false)
    }
    fn full_bitmap(&self,table:&ScanBinding<'_>)->Result<Option<Oid>,Self::AccessError>;
    fn bitmap_path(
        &self,
        source: &ScanBinding<'_>,
        column: u64,
        range: bool,
    ) -> Result<Option<Oid>, Self::AccessError>;
    fn endpoint_indexes(
        &self,
        source: &ScanBinding<'_>,
        column: u64,
    ) -> Result<Vec<super::LeafIndex>, Self::AccessError>;
    fn fulltext_access(
        &self,
        source: &ScanBinding<'_>,
    ) -> Result<Vec<catalog_types::FulltextIndex>, Self::AccessError>;
    fn required_column(&self,source:&ScanBinding<'_>,column:u64)->Result<bool,Self::AccessError>;
    fn working_table(&self,source:&ScanBinding<'_>)->Result<bool,Self::AccessError>;
    fn forced_parallel(&self) -> bool;
    fn index_scans_enabled(&self) -> bool;
    fn common_input(&self,source:&ScanBinding<'_>,ordinal:usize)->Result<bool,Self::AccessError>;
    fn debug_worker(&self)->bool;
    fn worker_source(&self,source:&ScanBinding<'_>)->bool;
    fn seqscan_enabled(&self) -> bool;

    fn ordered_access(
        &self,
        source: &ScanBinding<'_>,
        keys: &[u64],
        columns: &[u64],
        covering: bool,
    ) -> Result<Option<OrderedIndex>, Self::AccessError>;

    fn tuple_access(
        &self,
        source: &ScanBinding<'_>,
        predicates: &[Predicate],
        order: &[u64],
        bounded: bool,
    ) -> Result<Option<(Oid, values::TupleSearch)>, Self::AccessError>;

    fn index_access<V>(
        &self,
        source: &ScanBinding<'_>,
        allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64, bool) -> Option<V>,
    ) -> Result<Option<(Oid, V)>, Self::AccessError>;
}
