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

//! Classify the SQL shape before binding. Admission checks the bound query
//! and the generated plan separately.

use crate::{PreparedMetadata, QuerySource};
use parser::{BinaryOperator, NodeKind};
use sql_types::Oid;

const MAX_STATEMENT_BYTES: usize = 4096;
pub(super) const MAX_COLUMNS: usize = 32;
const MAX_PARAMETERS: usize = 8;

pub(super) fn direct_read(source: QuerySource<'_>) -> Option<parser::query::Query<'_>> {
    let query = source.node.as_query()?;
    let [table] = query.sources() else { return None };
    let table = table.as_named_table()?;
    if table.only || !query.has_only_projection_source_filter_limit()
        || query.limit().is_some() || !query.hints().is_empty()
    {
        return None;
    }
    query.projections().all(|p| {
        let expr = p.expression().as_node();
        expr.column_path().is_some() || expr.wildcard_path().is_some()
    }).then_some(query)
}

pub(super) fn qualified(source: QuerySource<'_>) -> bool {
    source.node.as_query().and_then(|q| q.sources().first()?.as_named_table()?.schema).is_some()
}

fn comparison(expr: parser::AstExpr<'_>) -> bool {
    use BinaryOperator::{Equal, Greater, GreaterEqual, Less, LessEqual};
    let Some((Equal | Greater | GreaterEqual | Less | LessEqual, a, b)) = expr.binary() else { return false };
    let pair = |column: parser::AstExpr<'_>, value: parser::AstExpr<'_>| {
        column.as_node().column_path().is_some() && value.kind() == NodeKind::Parameter
    };
    pair(a, b) || pair(b, a)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Candidate {
    Bypass,
    Direct { qualified: bool },
    Block,
    // Reuse binding only. Re-expand views and resolve partition and policy
    // scans with the executing role, snapshot and parameter values.
    Replan,
}

// Generic hits pass bound values directly to the executor. Object names
// (including array elements) need fresh catalog resolution.
fn reusable_parameter(oid: Oid) -> bool {
    oid.supports_value() && !oid.pseudo() && !oid.array_element().unwrap_or(oid).is_reg_type()
}

// Bound retained metadata even for SELECT * and RETURNING *.
pub(super) fn bounded(sql: &[u8], metadata: &PreparedMetadata) -> bool {
    sql.len() <= MAX_STATEMENT_BYTES && metadata.columns.len() <= MAX_COLUMNS
        && metadata.parameters.len() <= MAX_PARAMETERS
        && metadata.parameters.iter().all(|ty| ty.as_ref().and_then(|t| t.builtin()).is_some_and(reusable_parameter))
}

pub(super) fn candidate(source: QuerySource<'_>, metadata: &PreparedMetadata) -> Candidate {
    if !bounded(source.source, metadata) { return Candidate::Bypass; }
    let Some(query) = source.node.as_query() else { return Candidate::Bypass };
    if query.has_write_target() || !query.hints().is_empty()
        || source.node.materialized_with_clause().definitions().any(|d| d.query.as_query().is_none()) {
        return Candidate::Bypass;
    }
    if query.set_query().is_some() || query.with_clause().is_recursive() || source.node.contains_query_lock() {
        return Candidate::Block;
    }
    // The compact path recognizes integer key operands. Let the bound
    // block validator decide whether every other predicate is reusable.
    if direct_read(source).is_some_and(|q| direct_predicate(q, metadata)) {
        return Candidate::Direct { qualified: qualified(source) };
    }
    if query.sources().is_empty() && metadata.parameters.is_empty()
        && !query.projections().any(|p| p.expression().as_node().contains_subquery())
    {
        return Candidate::Bypass;
    }
    Candidate::Block
}

fn direct_predicate(query: parser::query::Query<'_>, metadata: &PreparedMetadata) -> bool {
    let Some(filter) = query.filter() else { return metadata.parameters.is_empty() };
    if !metadata.parameters.iter().flatten().all(|t| matches!(t.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8)) {
        return false;
    }
    if let Some((BinaryOperator::LogicalAnd, left, right)) = filter.binary() {
        return comparison(left) && comparison(right);
    }
    if filter.kind() == NodeKind::Between {
        use parser::expression::{between_lower, between_upper, predicate_subject};
        let node = filter.as_node();
        return predicate_subject(node).column_path().is_some()
            && between_lower(node).kind() == NodeKind::Parameter
            && between_upper(node).kind() == NodeKind::Parameter;
    }
    comparison(filter)
}
