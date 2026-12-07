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

//! Bound statements, relation metadata and expressions produced by name and type resolution.

use std::borrow::Cow;

use crate::{
    options, sources, vector, BindingWarning, BoundCommonTable, BoundDelete, BoundGrouping,
    BoundInsert, BoundLimit, BoundOrder, BoundSet, BoundUpdate, ColumnType, CommonTableRef,
    Expression, OutputTarget, PartitionSelection, Predicate, QueryLock, SelectOptions, ValueRef,
};

pub type Source = sql_logical_plan::Source<Predicate>;
pub type Sources = sql_logical_plan::Sources<Predicate>;

pub enum BoundStatement<'sql, E> {
    Query(BoundQuery<'sql>),
    Delete(BoundDelete<'sql, E>),
    Insert(BoundInsert<'sql, E>),
    Update(BoundUpdate<'sql, E>),
}

pub struct BoundWriteFrom<'sql> {
    pub common_tables: Vec<BoundCommonTable<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources,
    pub subqueries: Vec<BoundQuery<'sql>>,
}

pub struct BoundQuery<'sql> {
    pub options: SelectOptions,
    pub(crate) hints: options::QueryHints<'sql>,
    pub lock: Option<QueryLock>,
    pub output_target: Option<OutputTarget<'sql>>,
    pub projection: Vec<OutputColumn<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources,
    pub filter: Vec<Predicate>,
    pub named_window_columns: Vec<ValueRef>,
    pub grouping: Option<BoundGrouping>,
    pub having: Vec<Predicate>,
    pub warnings: Vec<BindingWarning>,
    pub order: Vec<BoundOrder>,
    pub limit: Option<BoundLimit>,
    pub(crate) approximate: Option<vector::BoundApproximate>,
    pub subqueries: Vec<BoundQuery<'sql>>,
    pub common_tables: Vec<BoundCommonTable<'sql>>,
    pub set: Option<Box<BoundSet<'sql>>>,
}

#[derive(Clone, Copy)]
pub struct BoundValuesColumn {
    pub type_cell: usize,
    pub ty: ColumnType,
}

pub enum BoundRelation<'sql> {
    Values { column_types: Vec<BoundValuesColumn>, cells: Vec<Expression>, generated: Option<(i64, Vec<u8>)> },
    Generator { argument: Expression, alias: Cow<'sql, [u8]>, name: &'sql [u8], generated_id: Option<i64> },
    Unnest { name: &'sql [u8], columns: Vec<(&'sql [u8], Expression)> },
    JsonTable(sources::BoundJsonTable<'sql>),
    Table(BoundTable<'sql>),
    View {
        table: BoundTable<'sql>,
        query: Box<BoundQuery<'sql>>,
    },
    Derived {
        query: Box<BoundQuery<'sql>>,
        alias: Cow<'sql, [u8]>,
        anonymous_id: Option<i64>,
        column_aliases: Vec<&'sql [u8]>,
        snapshot: Option<Box<Expression>>,
        hybrid_search: bool,
        lateral: bool,
    },
    CommonTable {
        reference: CommonTableRef,
        name: &'sql [u8],
        alias: Option<&'sql [u8]>,
    },
    WorkingTable {
        database: Vec<u8>,
        name: Vec<u8>,
        alias: Option<&'sql [u8]>,
    },
}

pub struct BoundTable<'sql> {
    pub id: u64,
    pub version: i64,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub alias: Option<&'sql [u8]>,
    pub database_explicit: bool,
    pub(crate) index_hints: Option<options::TableIndexHints<'sql>>,
    pub(crate) sampling: Option<options::Sampling>,
    pub(crate) snapshot: Option<Box<Expression>>,
    pub(crate) partitions: Option<Box<PartitionSelection>>,
}

pub use sql_logical_plan::OutputColumn;

pub use sql_logical_plan::ConcatSyntax;

pub use sql_logical_plan::BitwiseOperator;
