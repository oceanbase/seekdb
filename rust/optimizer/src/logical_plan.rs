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

//! Relational operations over bound expressions and logical column identities.

use query::{
    Expr, SortKey, Predicate, RelationRef, TargetEntry, RelationIndex,
};

pub enum SubqueryTest {
    Exists { negated: bool },
    Quantified {
        left: Expr,
        operator: query::ComparisonOperator,
        right: Expr,
        any: bool,
    },
}

#[derive(Default, Clone, Copy)]
pub struct RowLimit {
    pub count: Option<u64>,
    pub offset: u64,
}

pub enum ScalarProbe<'sql> {
    Rows(Box<RowProbe<'sql>>),
    RowTest { input: Box<LogicalPlan<'sql>>, test: Box<SubqueryTest>, correlated:bool },
    Query { kind: query::SubqueryKind, input: Box<LogicalPlan<'sql>>, independent: bool },
}

pub struct RowProbe<'sql> {
    pub distinct: bool,
    pub independent: bool,
    pub limit: RowLimit,
    pub input: LogicalPlan<'sql>,
    pub predicates: Vec<Predicate>,
    pub kind: query::SubqueryKind,
    pub children: Vec<(usize, ScalarProbe<'sql>)>,
    pub order: Vec<SortKey>,
    pub target: TargetEntry<'sql>,
}

/// Existing bindings moved from the recursive term and its defining CTE.
/// They expire at lowering, before the physical plan can enter a cache.
pub struct WorkTable<'sql> {
    pub name: Vec<u8>,
    pub alias: Option<std::borrow::Cow<'sql, [u8]>>,
    pub columns: Vec<std::borrow::Cow<'sql, [u8]>>,
}

pub struct RecursiveAnchor<'sql> {
    pub input: LogicalPlan<'sql>,
    pub work: WorkTable<'sql>,
}

pub enum LogicalPlan<'sql> {
    OneRow,
    Recursive {
        traversal: Option<(Box<query::TraversalSpec>, Vec<TargetEntry<'sql>>)>,
        // Share the original anchor allocation. Recursive bindings must
        // not enlarge the enum for every plan in an ordinary query.
        anchor: Box<RecursiveAnchor<'sql>>,
        /// Optional inner-joined base relation and its original range index.
        joined: Option<(usize, RelationRef<'sql>)>,
        distinct: bool,
        filter: Vec<Predicate>,
        projection: Vec<TargetEntry<'sql>>,
    },
    FunctionScan {
        alias: std::borrow::Cow<'sql, [u8]>,
        columns: Vec<Vec<u8>>,
        argument: Expr,
        ordinality: bool,
        probes: Vec<(usize, ScalarProbe<'sql>)>,
    },
    Sample {
        table: RelationRef<'sql>,
        block: bool,
        percent: Expr,
        seed: Option<Expr>,
    },
    Scan {
        lock: Option<query::QueryLock>,
        relation: RelationIndex,
        table: RelationRef<'sql>,
    },
    Set { values: bool, branches: Vec<(Self, query::SetBranchExecution)>, operator: sql_types::query::SetOperator },
    Values {
        cells: Vec<Expr>,
    },
    Inline {
        column_aliases: Vec<std::borrow::Cow<'sql, [u8]>>,
        row_presence: bool,
        lateral: bool,
        input: Box<Self>,
        schema: Vec<u8>,
        alias: Vec<u8>,
        name: Vec<u8>,
    },
    ScalarSubquery {
        input: Box<Self>,
    },
    ScalarApply {
        outer: Box<Self>,
        probes: Vec<(usize, ScalarProbe<'sql>)>,
    },
    SubqueryFilter {
        negated: bool,
        outer: Box<Self>,
        inner: Box<Self>,
        predicates: Vec<Predicate>,
        test: Box<SubqueryTest>,
    },
    Join {
        lock: Option<(Vec<RelationIndex>, query::QueryLock)>,
        left: Box<Self>,
        right: Box<Self>,
        kind: query::JoinKind,
        conditions: Vec<Predicate>,
        on_probes: Vec<(usize, ScalarProbe<'sql>)>,
    },
    Filter {
        input: Box<Self>,
        predicates: Vec<Predicate>,
    },
    Project {
        final_outputs: Vec<usize>,
        input: Box<Self>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Aggregate {
        input: Box<Self>,
        sets: Vec<Vec<usize>>,
        having: Vec<Predicate>,
        keys: Vec<SortKey>,
        having: Vec<Predicate>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Window {
        final_outputs: Vec<usize>,
        input: Box<Self>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Distinct {
        input: Box<Self>,
        prefix: usize,
        requested_order: usize,
        unordered_consumer: bool,
    },
    Order {
        input: Box<Self>,
        keys: Vec<SortKey>,
    },
    Page { input: Box<Self>, limit: query::Limit },
    Limit {
        input: Box<Self>,
        limit: RowLimit,
    },
}

#[derive(Debug)]
pub struct Unsupported;

impl From<Unsupported> for error::Error {
    fn from(_: Unsupported) -> Self {
        sql_error::unsupported()
    }
}
