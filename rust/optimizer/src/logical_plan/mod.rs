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

mod build;
mod subquery;
pub use build::{logical_plan, key_output};

use query::{Expr, Predicate, RelationIndex, RelationRef, SortKey, TargetEntry};

pub enum SubqueryTest {
    Exists {
        negated: bool,
    },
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

pub struct ScalarProbe<'sql> {
    pub independent: bool,
    pub limit: RowLimit,
    pub input: LogicalPlan<'sql>,
    pub predicates: Vec<Predicate>,
    pub kind: query::SubqueryKind,
    pub children: Vec<ScalarProbe<'sql>>,
    pub order: Vec<SortKey>,
    pub target: TargetEntry<'sql>,
}

pub enum LogicalPlan<'sql> {
    OneRow,
    FunctionScan {
        argument: Expr,
        ordinality: bool,
    },
    Scan {
        relation: RelationIndex,
        table: RelationRef<'sql>,
    },
    Append {
        branches: Vec<Self>,
    },
    Values {
        cells: Vec<Expr>,
    },
    Inline {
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
        probes: Vec<ScalarProbe<'sql>>,
    },
    SubqueryFilter {
        outer: Box<Self>,
        inner: Box<Self>,
        predicates: Vec<Predicate>,
        test: Box<SubqueryTest>,
    },
    Join {
        left: Box<Self>,
        right: Box<Self>,
        kind: query::JoinKind,
        conditions: Vec<Predicate>,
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
    },
    Order {
        input: Box<Self>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Self>,
        limit: RowLimit,
    },
}

/// No executable plan preserves the requested semantics. Optional searches
/// decline locally and keep the legal default instead of returning this error.
#[derive(Debug)]
pub struct Unsupported;

impl From<Unsupported> for error::Error {
    fn from(_: Unsupported) -> Self {
        sql_error::unsupported()
    }
}
