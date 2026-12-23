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

//! The handoff to codegen. Expressions retain bound column identities.
//! All storage handles are already authorized and access choices are final.

use crate::access::{IndexSearch, PrimaryKeySelection};
pub use crate::catalog::ColumnOrigin;
use crate::catalog::FulltextIndex;
use crate::{RowLimit, SubqueryTest};
use query::{Expr, JoinKind, Predicate, SortKey, TargetEntry, Var};

/// The output declaration is retained even when a rewrite replaces its expression.
/// Every operator, including the final projection of hidden columns, is explicit.
pub struct OptimizedPlan<'sql, T, I> {
    pub root: PlanNode<'sql, T, I>,
    pub output: Vec<TargetEntry<'sql>>,
}

/// Ordinals refer to the immediate input, before executor slots are assigned.
#[derive(Clone, Copy)]
pub struct OrderKey {
    pub column: usize,
    pub descending: bool,
    pub nulls_first: bool,
}

pub enum PlanNode<'sql, T, I> {
    Source(Box<Source<'sql, T, I>>),
    Filter {
        input: Box<Self>,
        predicates: Vec<Predicate>,
    },
    Project {
        input: Box<Self>,
        projection: Projection,
    },
    Sort {
        input: Box<Self>,
        keys: Vec<OrderKey>,
    },
    Aggregate {
        input: Box<Self>,
        keys: Vec<OrderKey>,
    },
    /// Bound against the aggregate outputs, before the result projection.
    Having {
        input: Box<Self>,
        predicates: Vec<Predicate>,
    },
    Window {
        input: Box<Self>,
        partition: Vec<OrderKey>,
        column: usize,
    },
    Distinct {
        input: Box<Self>,
        keys: Vec<OrderKey>,
    },
    Limit {
        input: Box<Self>,
        limit: RowLimit,
    },
}

/// The initial projection binds the targets, extra sort expressions and group
/// inputs together. Later projections consume their previously bound results.
pub enum Projection {
    Inputs {
        group_keys: Vec<SortKey>,
        hidden: Vec<Expr>,
        deferred: Vec<usize>,
        compute_after_group: bool,
    },
    AfterGroup,
    Final,
}

pub enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index {
        storage: I,
        value: IndexSearch,
    },
    ParallelScan,
    Fulltext {
        index: FulltextIndex,
        matched: query::FulltextMatch,
        output: u64,
    },
}

pub enum Source<'sql, T, I> {
    Scan {
        table: T,
        origin: ColumnOrigin,
        slots: Vec<u64>,
        access: AccessStrategy<I>,
    },
    Join {
        plan: JoinPlan<'sql, T, I>,
        positions: Option<Vec<usize>>,
    },
    Apply {
        outer: JoinPlan<'sql, T, I>,
        probes: Vec<Probe<'sql, T, I>>,
    },
    SubqueryFilter {
        outer: Input<'sql, T, I>,
        inner: Input<'sql, T, I>,
        predicates: Vec<Predicate>,
        test: Box<SubqueryTest>,
        use_membership: bool,
    },
    Append(Vec<OptimizedPlan<'sql, T, I>>),
    Function,
    OneRow,
    Values(Vec<Expr>),
    Inline(Input<'sql, T, I>),
    ScalarSubquery(Box<OptimizedPlan<'sql, T, I>>),
}

pub enum Input<'sql, T, I> {
    Table {
        table: T,
        slots: Vec<u64>,
        origin: ColumnOrigin,
    },
    Function {
        fields: Vec<sql_types::SqlType>,
        argument: Expr,
        ordinality: bool,
    },
    Query {
        plan: Box<OptimizedPlan<'sql, T, I>>,
        origin: ColumnOrigin,
    },
}

/// The outer child is a complete left-deep tree. A probe accepts one bound
/// relation, function or subquery as its inner child.
pub enum JoinPlan<'sql, T, I> {
    OneRow,
    /// Prepend the parent slots before evaluating this block's expressions.
    BindOuter(Box<Self>),
    Driver {
        input: Input<'sql, T, I>,
        selection: PrimaryKeySelection,
    },
    Filter {
        input: Box<Self>,
        predicates: Vec<Predicate>,
    },
    Join(Box<Join<'sql, T, I>>),
}

pub struct Join<'sql, T, I> {
    pub outer: JoinPlan<'sql, T, I>,
    pub inner: Input<'sql, T, I>,
    pub kind: JoinKind,
    pub lateral: bool,
    pub conditions: Vec<Predicate>,
    pub method: JoinMethod<I>,
}

pub enum JoinMethod<I> {
    NestedLoop,
    Primary(Var),
    Index { index: I, key: Var },
    Lookup { outer: Vec<Var>, inner: usize },
}

pub enum Probe<'sql, T, I> {
    Integer {
        input: JoinPlan<'sql, T, I>,
        strategy: Box<ProbeStrategy>,
    },
    General {
        kind: query::SubqueryKind,
        independent: bool,
        plan: Box<OptimizedPlan<'sql, T, I>>,
    },
}

pub enum ProbeStrategy {
    FirstInteger {
        key: Expr,
        inner: Expr,
        output: Expr,
    },
    IntegerExists {
        outer: Expr,
        inner: Expr,
    },
}

pub enum ColumnOrigins {
    SingleTable(ColumnOrigin),
    Relations(Vec<ColumnOrigin>),
}

impl ColumnOrigins {
    pub fn get(&self, relation: Option<query::RelationIndex>) -> Option<&ColumnOrigin> {
        match self {
            Self::SingleTable(origin) => Some(origin),
            Self::Relations(origins) => {
                relation.and_then(|query::RelationIndex(id)| origins.get(id))
            }
        }
    }
}
