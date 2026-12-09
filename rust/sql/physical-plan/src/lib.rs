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

use scalar::{PhysicalExpr, RowLayout, SqlType};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub enum RowSelection {
    Full,
    PrimaryKey(i64),
    PrimaryRange { first: i64, last: i64 },
}

#[derive(Clone, Copy)]
pub enum KeyOperand {
    Signed(i64),
    Parameter(usize),
}

#[derive(Clone, Copy)]
pub enum KeyAccess {
    Full,
    Point(KeyOperand),
    Range { lower: KeyOperand, upper: KeyOperand },
}

pub struct Projection {
    pub filter: Vec<Arc<PhysicalExpr>>,
    pub projection: Vec<Arc<PhysicalExpr>>,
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
    Base(KeyAccess),
    Index { storage: I, value: scalar::Value },
    ParallelScan,
    Ann(AnnSearch),
    Fulltext(FulltextSearch),
}

#[derive(Clone, Copy)]
pub struct SortKey {
    pub slot: usize,
    pub descending: bool,
    pub nulls_first: bool,
}

pub struct Sum {
    pub slot: usize,
    pub ty: scalar::DecimalType,
}

pub enum ReadOperator {
    Sort(Vec<SortKey>),
    Distinct(Vec<SortKey>),
    Sum(Vec<Sum>),
    Limit(u64),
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
    Singleton,
    Table { table: T, access: TableAccess<I> },
    Join(IndexJoin<T, I>),
}

pub struct PhysicalQuery<T, I> {
    pub input: ReadSource<T, I>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub project: Projection,
    pub operators: Vec<ReadOperator>,
    pub output: RowLayout,
}

pub mod write;
