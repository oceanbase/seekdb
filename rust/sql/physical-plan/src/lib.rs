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

/// Search a ready HNSW L2 index on the statement snapshot.
pub struct AnnSearch {
    pub index_id: u64,
    pub index_version: i64,
    pub output_column: u64,
    pub index_name: Vec<u8>,
    pub vector: Box<[f32]>,
    pub ef_search: Option<u32>,
    pub count: u64,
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

/// The inner child of an index nested loop is a correlated scan. Its key
/// comes from the outer row, and each secondary match is read from the heap.
pub struct IndexProbe<T, I> {
    pub table: T,
    pub index: I,
}

pub struct IndexNestedLoopJoin<T, I> {
    pub outer: Box<PhysicalNode<T, I>>,
    pub inner: IndexProbe<T, I>,
    pub outer_slot: usize,
}

pub enum Projection {
    Expressions(Vec<Arc<PhysicalExpr>>),
    /// Keep the leading output columns, discarding hidden sort keys.
    Prefix,
}

pub enum PhysicalNode<T, I> {
    OneRow,
    Scan { table: T, access: TableAccess<I> },
    Filter { input: Box<Self>, predicates: Vec<Arc<PhysicalExpr>> },
    Projection { input: Box<Self>, expressions: Projection, output: RowLayout },
    Sort { input: Box<Self>, keys: Vec<SortKey> },
    Distinct { input: Box<Self>, keys: Vec<SortKey> },
    Aggregate { input: Box<Self>, sums: Vec<Sum> },
    Limit { input: Box<Self>, count: u64 },
    IndexNestedLoopJoin(IndexNestedLoopJoin<T, I>),
}

impl<T, I> PhysicalNode<T, I> {
    pub fn unary_input(&self) -> Option<&Self> {
        match self {
            Self::Filter { input, .. } | Self::Projection { input, .. } |
            Self::Sort { input, .. } | Self::Distinct { input, .. } |
            Self::Aggregate { input, .. } | Self::Limit { input, .. } => Some(input),
            Self::OneRow | Self::Scan { .. } | Self::IndexNestedLoopJoin(_) => None,
        }
    }
}

pub struct PhysicalQuery<T, I> {
    pub root: PhysicalNode<T, I>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub output: RowLayout,
}

pub mod write;
