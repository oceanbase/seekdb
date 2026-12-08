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

use sql_scalar::{NodeId, Program, RowLayout};

pub enum RowSelection {
    Full,
    PrimaryKey(i64),
}

pub struct Projection {
    pub expressions: Program,
    pub filter: Vec<NodeId>,
    pub projection: Vec<NodeId>,
    pub output: RowLayout,
}

/// Search a ready HNSW L2 index on the statement snapshot.
pub struct AnnSearch {
    pub index_id: u64,
    pub index_version: i64,
    pub output_column: u64,
    pub index_name: Vec<u8>,
    pub vector: Box<[f32]>,
    pub ef_search: Option<u32>,
}

pub struct FulltextSearch {
    pub index_id: u64,
    pub index_version: i64,
    pub index_name: Vec<u8>,
    pub output_column: u64,
    pub search: Box<[u8]>,
}

pub enum TableAccess<I> {
    Base(RowSelection),
    Index { storage: I, value: sql_scalar::Value },
    ParallelScan,
    Ann(AnnSearch),
    Fulltext(FulltextSearch),
}

pub struct ProjectPlan<I> {
    pub input: I,
    pub project: Projection,
}

pub struct LimitPlan<I> {
    pub input: I,
    pub count: u64,
}

/// Scan the outer table and probe the inner secondary index with its key slot.
/// Each match supplies a primary key for the lookup on the inner base table.
pub struct IndexJoin<T, I> {
    pub outer: T,
    pub inner: T,
    pub outer_slot: usize,
    pub index: I,
}

pub enum ReadSource<T, I> {
    Table { table: T, access: TableAccess<I> },
    Join(IndexJoin<T, I>),
}

pub type PhysicalQuery<T, I> = LimitPlan<ProjectPlan<ReadSource<T, I>>>;

/// A reusable prepared read with a key supplied by the protocol at execution.
pub struct PreparedPoint<T> {
    pub table: T,
    pub project: Projection,
}

pub mod write;
