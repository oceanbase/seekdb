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

use crate::logical_plan::scope::Scope;
use query::{Expr, SortKey, Predicate, TargetEntry, RelationIndex};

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
    RowTest { input: Box<LogicalOperator<'sql>>, test: Box<SubqueryTest>, correlated:bool },
    Query { kind: query::SubqueryKind, input: Box<LogicalOperator<'sql>>, independent: bool },
}

pub struct RowProbe<'sql> {
    pub strategy:Option<Box<crate::physical_planner::probe::ProbeStrategy>>,
    pub distinct: bool,
    pub independent: bool,
    pub limit: RowLimit,
    pub input: LogicalOperator<'sql>,
    pub predicates: Vec<Predicate>,
    pub kind: query::SubqueryKind,
    pub children: Vec<(usize, ScalarProbe<'sql>)>,
    pub order: Vec<SortKey>,
    pub target: TargetEntry<'sql>,
}

/// Existing bindings moved from the recursive term and its defining CTE.
/// Planning consumes these bindings before a physical plan can enter a cache.
pub struct WorkTable<'sql> {
    pub name: Vec<u8>,
    pub alias: Option<std::borrow::Cow<'sql, [u8]>>,
    pub columns: Vec<std::borrow::Cow<'sql, [u8]>>,
}

pub struct RecursiveAnchor<'sql> {
    pub strategy: Option<crate::physical_planner::recursive::Strategy>,
    pub input: LogicalOperator<'sql>,
    pub work: WorkTable<'sql>,
}

/// Source boundaries that disappear when a FROM list becomes a join tree.
/// Only plain, unhinted lists and explicit joins can change order.
#[derive(PartialEq, Eq)]
pub enum JoinScope {
    /// Original range identities in the chosen input order of this block.
    Ordered(Box<[RelationIndex]>),
    Fixed,
    Comma(usize),
    Explicit(usize),
}

impl JoinScope {
    pub(crate) fn from_scope(q: &Scope<'_>) -> Self {
        if q.input.operands.len() < 2 || q.input.lock.is_some() || !q.apply.is_empty()
            || !q.definitions.is_empty() || q.input.hinted
            || !q.output.window_columns.is_empty() || q.limit.is_some()
            || !q.order.is_empty() || q.output.distinct || q.input.set.is_some()
        {
            return Self::Fixed;
        }
        if q.input.joins.roots.len() == q.input.operands.len() {
            return Self::Comma(q.input.operands.len());
        }
        if q.input.joins.roots.len() == 1 && q.input.joins.nodes.iter().all(|(_, source)| match source {
            query::Source::Table(_) => true,
            query::Source::Join { keys, using_alias, .. } => keys.is_empty() && using_alias.is_none(),
        }) {
            return Self::Explicit(q.input.operands.len());
        }
        Self::Fixed
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum SetBranchExecution {
    #[default]
    Read,
    /// Retain the typed input to a binary operator without scanning it.
    Empty,
    /// Remove the input and simplify the parent operation.
    Pruned,
}

pub enum LogicalOperator<'sql> {
    Modify {
        command: Box<super::Modification>,
        strategy: Option<Box<crate::physical_planner::write::WriteStrategy>>,
    },
    /// A projection over a graph of lexical bindings, before lowering
    /// scoped references into explicit joins and scalar probes.
    Scope(Box<Scope<'sql>>),
    OneRow,
    Recursive {
        traversal: Option<(Box<query::TraversalSpec>, Vec<TargetEntry<'sql>>)>,
        // Share the original anchor allocation. Recursive bindings must
        // not enlarge the enum for every plan in an ordinary query.
        anchor: Box<RecursiveAnchor<'sql>>,
        /// Optional inner-joined base relation and its original range index.
        joined: Option<(usize, crate::ScanBinding<'sql>)>,
        distinct: bool,
        filter: Vec<Predicate>,
        projection: Vec<TargetEntry<'sql>>,
    },
    FunctionScan {
        cast: bool,
        alias: std::borrow::Cow<'sql, [u8]>,
        columns: Vec<Vec<u8>>,
        argument: Expr,
        ordinality: bool,
        probes: Vec<(usize, ScalarProbe<'sql>)>,
    },
    Sample {
        table: crate::ScanBinding<'sql>,
        block: bool,
        percent: Expr,
        seed: Option<Expr>,
    },
    Scan {
        strategy: Option<Box<crate::physical_planner::scan::ScanStrategy>>,
        lock: Option<query::QueryLock>,
        relation: RelationIndex,
        table: crate::ScanBinding<'sql>,
    },
    Set { strategy: Option<Box<crate::physical_planner::set::SetStrategy>>, values: bool, branches: Vec<(Self, SetBranchExecution)>, operator: sql_types::query::SetOperator },
    Values {
        cells: Vec<Expr>,
    },
    Inline {
        /// CTE readers preserve their own evaluation and visibility boundary.
        common_table: bool,
        view: Option<sql_types::Oid>,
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
        strategy: Option<Box<crate::physical_planner::apply::ApplyPlan>>,
        outer: Box<Self>,
        probes: Vec<(usize, ScalarProbe<'sql>)>,
    },
    SubqueryFilter {
        strategy: Option<Box<crate::physical_planner::subquery::SubqueryStrategy>>,
        negated: bool,
        outer: Box<Self>,
        inner: Box<Self>,
        predicates: Vec<Predicate>,
        test: Box<SubqueryTest>,
    },
    Join {
        strategy: Option<crate::physical_planner::join::JoinPlan>,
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
        join_scope: JoinScope,
        final_outputs: Vec<usize>,
        input: Box<Self>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Aggregate {
        join_scope: JoinScope,
        strategy: Option<crate::physical_planner::aggregate::AggregateStrategy>,
        /// An explicit grouping clause, even GROUP BY (), has its own semantics.
        implicit_group: bool,
        /// ORDER BY may contain an aggregate absent from the target list.
        order_uses_input: bool,
        input: Box<Self>,
        sets: Vec<Vec<usize>>,
        having: Vec<Predicate>,
        keys: Vec<SortKey>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Window {
        strategy:Option<crate::physical_planner::window::WindowStrategy>,
        final_outputs: Vec<usize>,
        input: Box<Self>,
        columns: Vec<TargetEntry<'sql>>,
    },
    Distinct {
        strategy: Option<crate::physical_planner::distinct::DistinctStrategy>,
        input: Box<Self>,
        prefix: usize,
        requested_order: usize,
        unordered_consumer: bool,
    },
    Order {
        strategy: Option<crate::physical_planner::OrderStrategy>,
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
