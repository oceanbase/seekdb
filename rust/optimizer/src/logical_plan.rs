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

pub enum LogicalPlan<'sql> {
    OneRow,
    Scan {
        relation: RelationIndex,
        table: RelationRef<'sql>,
    },
    Values {
        cells: Vec<Expr>,
    },
    Inline {
        input: Box<Self>,
        alias: Vec<u8>,
        name: Vec<u8>,
    },
    ScalarSubquery {
        input: Box<Self>,
    },
    SubqueryFilter {
        outer: Box<Self>,
        inner: RelationRef<'sql>,
        predicates: Vec<Predicate>,
        test: Box<SubqueryTest>,
    },
    Join {
        left: Box<Self>,
        right: Box<Self>,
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
        count: u64,
    },
}

#[derive(Debug)]
pub struct Unsupported;

impl From<Unsupported> for error::Error {
    fn from(_: Unsupported) -> Self {
        sql_error::unsupported()
    }
}
