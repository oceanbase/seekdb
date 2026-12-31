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

//! Admission is intentionally narrower than the set of executable reads.
//! Check both the source dependencies and the resulting physical plan.
use crate::{rows::Access, select::ReadPlan, PreparedMetadata, QuerySource};
use parser::{BinaryOperator, NodeKind};
use physical_plan::{PrimaryKeyOperand, PrimaryKeySelection};
use sql_types::Oid;
use ::plan_cache::{PlanDecision, TemplateCost};

const MAX_STATEMENT_BYTES: usize = 4096;
const MAX_COLUMNS: usize = 32;

// The AST rules exclude extra dependencies. The physical scan below
// decides whether the resulting plan can outlive this execution.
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

pub(super) fn candidate(source: QuerySource<'_>, metadata: &PreparedMetadata) -> bool {
    // Bound retained projection metadata even for SELECT * on very wide tables.
    if source.source.len() > MAX_STATEMENT_BYTES || metadata.columns.len() > MAX_COLUMNS || metadata.parameters.len() > 2
        || !metadata.parameters.iter().all(|ty| ty.as_ref().is_some_and(|t|
            matches!(t.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8)))
    {
        return false;
    }
    let Some(query) = direct_read(source) else { return false };
    let Some(filter) = query.filter() else { return metadata.parameters.is_empty() };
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

pub(super) fn dependency(access: &Access<'_>) -> Option<catalog::Relation> {
    let bindings = access.bindings.borrow();
    let [binding] = bindings.as_slice() else { return None };
    let table = &binding.table;
    (!table.is_partitioned() && !table.has_descendants() && !table.has_row_security()
        && !table.codec().has_virtual_columns()).then(|| table.clone())
}

pub(super) fn cacheable(access: &Access<'_>, plan: &ReadPlan) -> Option<catalog::Relation> {
    if plan.columns().iter().any(|column| column.computed) { return None; }
    let table = dependency(access)?;
    let (id, _) = plan.template_scan()?;
    (!id.is_virtual() && id.version == table.version()).then_some(table)
}

/// A generic decision alone is insufficient. The scan must be reusable
/// on a new snapshot and have a cost suitable for a later auto decision.
pub(super) fn template(
    access: &Access<'_>, plan: &ReadPlan, decision: &PlanDecision,
) -> Option<(catalog::Relation, TemplateCost)> {
    let cost = decision.template_cost()?;
    Some((cacheable(access, plan)?, cost))
}

// All seek bounds must still reference runtime parameters. In particular,
// a custom index probe may embed the first execution's value in its key.
pub(super) fn parameterized_key(plan: &ReadPlan) -> bool {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let dynamic = |bound| matches!(bound, Included(PrimaryKeyOperand::Parameter(_))
        | Excluded(PrimaryKeyOperand::Parameter(_)) | Unbounded);
    match plan.template_scan().map(|(_, key)| key) {
        Some(PrimaryKeySelection::Point(PrimaryKeyOperand::Parameter(_))) => true,
        Some(PrimaryKeySelection::Range { lower, upper }) => dynamic(lower) && dynamic(upper),
        _ => false,
    }
}
