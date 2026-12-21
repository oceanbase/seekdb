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

//! Strict equalities on both sides of a binary join reject the NULL
//! extension. Move them to the join before choosing an access path.

use super::{access, LogicalPlan, PlanCatalog, RelationIndex};
use query::{Expr, JoinKind, Predicate};

pub(super) fn outer<C: PlanCatalog>(
    node: &mut LogicalPlan<'_>,
    filters: &mut Vec<Predicate>,
    catalog: &C,
    first_row: bool,
) -> Result<bool, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return Ok(false);
    };
    if !first_row && catalog.join_methods().merge && catalog.sort_enabled()
        && on_probes.is_empty() && matches!(kind, JoinKind::Inner | JoinKind::Left) {
        if let (LogicalPlan::Scan { table:l, relation:RelationIndex(0), .. },
                LogicalPlan::Scan { table:r, relation:RelationIndex(1), .. }) = (&**left, &**right) {
            let predicate = match (conditions.as_slice(), filters.as_slice()) {
                ([on], []) => Some(on),
                ([], [filter]) if *kind == JoinKind::Inner => Some(filter),
                _ => None,
            };
            if let Some((outer, inner)) = predicate.and_then(|p|access::join_equality(p,RelationIndex(1))) {
                if let Some(key) = outer.catalog_id().filter(|_| outer.column_type.sql_type.is_signed_integer()) {
                    return prefer_merge(catalog,l,key.0,r,inner);
                }
            }
        }
    }
    if *kind != JoinKind::Left
        || !on_probes.is_empty()
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return Ok(false);
    }
    let (
        LogicalPlan::Scan {
            table: l,
            relation: RelationIndex(0),
            ..
        },
        LogicalPlan::Scan {
            table: r,
            relation: RelationIndex(1),
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    let [predicate] = filters.as_slice() else {
        return Ok(false);
    };
    let Some((outer, inner)) = access::join_equality(predicate, RelationIndex(1)) else {
        return Ok(false);
    };
    let Some(key) = outer.catalog_id() else {
        return Ok(false);
    };
    if !outer.column_type.sql_type.is_signed_integer() {
        return Ok(false);
    }
    *kind = JoinKind::Inner;
    *conditions = std::mem::take(filters);
    if first_row || !catalog.join_methods().merge || !catalog.sort_enabled() {
        return Ok(false);
    }
    prefer_merge(catalog, l, key.0, r, inner)
}

pub(super) fn prefer_merge<C: PlanCatalog>(
    catalog: &C, l: &query::RelationRef<'_>, lhs: u64, r: &query::RelationRef<'_>, rhs: u64,
) -> Result<bool, C::Error> {
    // A merge walks duplicate ranges sequentially. Prefer it when a
    // hash lookup would revisit many entries in a bucket for both sides.
    let duplicates = |table, column| -> Result<f32, C::Error> {
        let rows = catalog.estimated_rows(table)?.unwrap_or(1000.);
        let distinct = catalog.estimated_groups(table, column)?.unwrap_or(200.);
        Ok(rows / distinct.max(1.))
    };
    Ok(duplicates(l, lhs)? > 4. && duplicates(r, rhs)? > 4.)
}
