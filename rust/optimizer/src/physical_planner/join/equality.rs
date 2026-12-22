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

//! Infer primary point predicates on validated inner join edges.
use super::{Input, JoinStats};
use query::{ColumnRef, Comparison, ComparisonType, Expr, Predicate, Var};
use std::collections::BTreeMap;

/// The caller has verified a plain inner join of same-type signed integers.
/// Follow equality chains through non-key columns to find possible driving keys.
/// Keep the bound join and filter predicates for residual and NULL checks.
pub(super) fn infer_points(
    optimizer: &crate::Optimizer,
    inputs: &mut [Input],
    stats: &[JoinStats],
    clauses: &[&mut Vec<Predicate>],
    filters: &mut Vec<Predicate>,
    local: &[Predicate],
) {
    let mut pending: Vec<_> = filters.iter().chain(local).filter_map(|p| match p {
        Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(v)),
            right: c @ Expr::SignedInteger { .. },
            ..
        } if crate::access::key_comparison(*operator) == Some(Comparison::Eq) => Some((v, c)),
        _ => None,
    }).collect();
    if pending.is_empty() {
        return;
    }

    // Reorder has checked every column identity and every column-column
    // comparison. Each column's edges are consumed once, including cycles.
    let id = |v: &Var| (v.relation.0, v.catalog_id().map(|c| c.0));
    let mut links = BTreeMap::<_, Vec<_>>::new();
    for p in clauses.iter().flat_map(|c| c.iter()).chain(filters.iter()) {
        if let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            ..
        } = p {
            links.entry(id(a)).or_default().push(b);
            links.entry(id(b)).or_default().push(a);
        }
    }

    let mut derived = Vec::new();
    while let Some((column, value)) = pending.pop() {
        let Some(neighbors) = links.remove(&id(column)) else { continue };
        for key in neighbors {
            if !links.contains_key(&id(key)) {
                continue;
            }
            pending.push((key, value));
            let i = key.relation.0;
            if inputs[i].point || key.catalog_id().is_none_or(|id| id.0 != stats[i].primary) {
                continue;
            }
            let point = Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(key.clone())),
                right: value.clone(),
                operator: query::ComparisonOperator::Native(Comparison::Eq),
                comparison_type: ComparisonType::Value,
            };
            if optimizer.can_drive(&point) {
                inputs[i].point = true;
                derived.push(point);
            }
        }
    }
    filters.append(&mut derived);
}
