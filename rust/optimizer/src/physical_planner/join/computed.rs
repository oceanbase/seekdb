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

//! Cost equalities whose inputs span more than two relations.
use super::{Graph, LogicalPlan, PlanCatalog, Spine};
pub(super) use crate::physical_planner::query::product::cardinality;
use query::{ColumnRef, Comparison, Expr, Predicate, Var};

/// A scalar subscript with two plain inputs can run as soon as both
/// are bound. Slices and expressions in the index stay in their original scope.
fn subscript(expr: &Expr) -> Option<(&Var, &Var)> {
    let Expr::Call {
        function, operands, ..
    } = expr
    else {
        return None;
    };
    match function {
        query::Function::ArrayElement => {}
        query::Function::ArraySubscript(spec) if !spec.is_slice() => {}
        _ => return None,
    }
    let [Expr::Column(ColumnRef::Column(array)), Expr::Column(ColumnRef::Column(index))] =
        operands.as_ref()
    else {
        return None;
    };
    // JSONB and NAME share the subscript syntax, but not array semantics.
    array.column_type.sql_type.oid().array_element()?;
    Some((array, index))
}

fn equality(p: &Predicate) -> Option<(&Var, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), other)
        | (other, Expr::Column(ColumnRef::Column(v))) => Some((v, other)),
        _ => None,
    }
}

fn computed_key(p: &Predicate) -> Option<usize> {
    let (v, other) = equality(p)?;
    let (array, index) = subscript(other)?;
    Some(v.relation.0.max(array.relation.0).max(index.relation.0))
}

// Only the validated inner join list can move these WHERE terms into ON.
// Keep the ordinary prefix rules for outer and lateral joins untouched.
pub(super) fn place(spine: &mut Spine<'_, '_>, filters: &mut Vec<Predicate>) {
    for p in std::mem::take(filters) {
        if let Some(last) = computed_key(&p) {
            spine.joins[last - 1].push(p);
        } else {
            filters.push(p);
        }
    }
}

fn remappable(expr: &Expr, n: usize) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 < n,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::UserVariable(_)
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. }
        | Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        } => false,
        _ => !expr.any_child(|v| !remappable(v, n)),
    }
}

pub(super) fn eligible(
    n: usize,
    columns: &[query::TargetEntry<'_>],
    order: &[query::SortKey],
    filters: &[Predicate],
) -> bool {
    // A flat list has no explicit join boundaries to collapse. Bound the
    // search at 1024 subsets independently of session settings.
    const MAX_INPUTS: usize = 10;
    (3..=MAX_INPUTS).contains(&n)
        && filters.len() <= 4 * n
        && filters.iter().any(|p| computed_key(p).is_some())
        && columns
            .iter()
            .map(|c| &c.expression)
            .chain(order.iter().map(|s| &s.expression))
            .all(|expr| {
                !expr.is_volatile() && !expr.contains_set_returning_call() && remappable(expr, n)
            })
}

// An OR of column restrictions stays in WHERE. Do not estimate it as a
// conjunction or let arbitrary expressions move across a join.
fn restrictions(p: &Predicate) -> bool {
    let Predicate::Logical {
        operator: query::LogicalOperator::Or,
        operands,
    } = p
    else {
        return false;
    };
    operands.iter().all(|e| {
        let Expr::Predicate(term) = e else {
            return false;
        };
        matches!(
            equality(term),
            Some((_, Expr::Literal(_) | Expr::SignedInteger { .. }))
        )
    })
}

fn probe<C: PlanCatalog>(catalog: &C, spine: &Spine<'_, '_>, key: &Var) -> Result<bool, C::Error> {
    let LogicalPlan::Scan { table, .. } = &*spine.tables[key.relation.0] else {
        return Ok(false);
    };
    if key.catalog_id().is_none()
        || !catalog.index_scans_enabled()
        || !catalog.join_methods().nested_loop
    {
        return Ok(false);
    }
    catalog.has_probe_index(table.id, key)
}

pub(super) fn graph<C: PlanCatalog>(
    catalog: &C,
    spine: &Spine<'_, '_>,
    filters: &[Predicate],
) -> Result<Option<Graph>, C::Error> {
    let n = spine.tables.len();
    if spine.joins.iter().any(|on| !on.is_empty()) {
        return Ok(None);
    }
    let mut rows = Vec::with_capacity(n);
    for leaf in &spine.tables {
        let count = match &**leaf {
            LogicalPlan::Scan { table, .. } => catalog.product_rows(table)?.map(f64::from),
            _ => cardinality(leaf).map(|v| v as f64),
        };
        let Some(count) = count.filter(|r| r.is_finite() && *r >= 0.) else {
            return Ok(None);
        };
        rows.push(count.max(1.));
    }
    let distinct = |v: &Var| -> Result<f64, C::Error> {
        let i = v.relation.0;
        let groups = match (&*spine.tables[i], v.catalog_id()) {
            (LogicalPlan::Scan { table, .. }, Some(id)) => {
                catalog.estimated_join_keys(table, id.0)?.map(f64::from)
            }
            _ => None,
        };
        Ok(groups.unwrap_or(rows[i].min(200.)).max(1.))
    };
    let mut graph = Graph {
        rows: rows.clone(),
        edges: vec![vec![]; n],
        probes: vec![0; n],
    };
    for p in filters {
        if !p.is_immutable() || p.any_child(|e| !remappable(e, n)) {
            return Ok(None);
        }
        let Some((v, other)) = equality(p) else {
            if restrictions(p) {
                continue;
            }
            return Ok(None);
        };
        let i = v.relation.0;
        // Subscripts do not have expression statistics. Estimate the
        // match rate from the compared column's non-null distinct count.
        let mut groups = distinct(v)?;
        let mask = match other {
            Expr::Column(ColumnRef::Column(b)) => {
                for (key, other) in [(v, b), (b, v)] {
                    if probe(catalog, spine, key)? {
                        graph.probes[key.relation.0] |= 1 << other.relation.0;
                    }
                }
                groups = groups.max(distinct(b)?);
                1u64 << b.relation.0
            }
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => {
                graph.rows[i] = (graph.rows[i] / groups).max(1.);
                continue;
            }
            _ => {
                let Some((array, index)) = subscript(other) else {
                    return Ok(None);
                };
                (1u64 << array.relation.0) | (1u64 << index.relation.0)
            }
        } | (1u64 << i);
        if mask.count_ones() < 2 {
            return Ok(None);
        }
        for (j, edges) in graph.edges.iter_mut().enumerate() {
            if mask & (1 << j) != 0 {
                edges.push((mask ^ (1 << j), 1. / groups));
            }
        }
    }
    // Estimate plain join keys before charging for residual evaluations.
    for edges in &mut graph.edges {
        edges.sort_by_key(|(mask, _)| mask.count_ones());
    }
    Ok(Some(graph))
}
