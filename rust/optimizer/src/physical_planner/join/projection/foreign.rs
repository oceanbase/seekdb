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

//! Cost an equijoin with a constant key and a further lookup on a
//! remaining member of the key. A validated foreign key changes the
//! estimate, never which predicates must be enforced.
use super::Requirements;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationRef};
use sql_types::Oid;

struct Join<'a, 's> {
    tables: [&'a RelationRef<'s>; 3],
    pairs: Vec<(u64, u64)>,
    pub fixed: usize,
    pub lookup: (u64, u64),
}

#[derive(Clone)]
pub struct ForeignJoin {
    pub keys: Vec<(u64, u64)>,
    pub fixed: (u64, u64),
    pub lookup: Option<(u64, u64)>,
}

fn pair(p: &Predicate, relation: usize) -> Option<(u64, u64)> {
    let (v, id) = access::join_equality(p, query::RelationIndex(relation))?;
    if v.relation.0 != 0 || v.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some((v.catalog_id()?.0, id))
}

fn inputs<'a, 's>(node: &'a LogicalOperator<'s>, spec: &Requirements<'_>) -> Option<Join<'a, 's>> {
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            operator,
            right: Expr::SignedInteger { .. },
            ..
        },
    ] = spec.filter
    else {
        return None;
    };
    if v.relation.0 != 0
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_)))
    {
        return None;
    }
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        on_probes,
        kind: JoinKind::Inner,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let [p] = conditions.as_slice() else {
        return None;
    };
    if !on_probes.is_empty() {
        return None;
    }
    let (x, z) = pair(p, 2)?;
    let LogicalOperator::Join {
        left: a,
        right: b,
        conditions,
        on_probes,
        kind: JoinKind::Inner,
        lock: None,
        ..
    } = &**left
    else {
        return None;
    };
    if conditions.len() < 2 || !on_probes.is_empty() {
        return None;
    }
    let (
        LogicalOperator::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: b,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: c,
            lock: None,
            ..
        },
    ) = (&**a, &**b, &**right)
    else {
        return None;
    };
    let tables: [&RelationRef<'_>; 3] = [a, b, c];
    if tables
        .iter()
        .any(|t| t.index_hints.is_some() || t.sampling.is_some())
    {
        return None;
    }
    let pairs = conditions
        .iter()
        .map(|p| pair(p, 1))
        .collect::<Option<Vec<_>>>()?;
    let id = v.catalog_id()?.0;
    let fixed = pairs.iter().position(|(k, _)| *k == id)?;
    if x == id {
        return None;
    }
    let y = pairs.iter().find(|(k, _)| *k == x)?.1;
    Some(Join {
        tables,
        pairs,
        fixed,
        lookup: (y, z),
    })
}

pub(super) fn estimate<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
) -> Result<Option<ForeignJoin>, C::Error> {
    let Some(Join {
        tables: [a, b, c],
        mut pairs,
        fixed,
        lookup,
    }) = inputs(node, spec)
    else {
        return Ok(None);
    };
    let (Some(na), Some(nb), Some(nc)) = (
        catalog.estimated_rows(a)?,
        catalog.estimated_rows(b)?,
        catalog.estimated_rows(c)?,
    ) else {
        return Ok(None);
    };
    let mapping = pairs.iter().map(|&(x, y)| (y, x)).collect::<Vec<_>>();
    let referenced = catalog.foreign_join(b, a, &mapping)?;
    let fixed = pairs.remove(fixed);
    let (Some(dx), Some(dy)) = (
        catalog.estimated_join_keys(a, fixed.0)?,
        catalog.estimated_join_keys(b, fixed.1)?,
    ) else {
        return Ok(None);
    };
    let left = (na / dx.max(1.)).max(1.);
    let right = (nb / dy.max(1.)).max(1.);
    // The fixed equality already filters both scans. Count its selectivity
    // only once for a foreign key, and skip it among the residual keys.
    let mut rows = right;
    if !referenced {
        rows *= left;
        for &(x, y) in &pairs {
            let (Some(da), Some(db)) = (
                catalog.estimated_join_keys(a, x)?,
                catalog.estimated_join_keys(b, y)?,
            ) else {
                return Ok(None);
            };
            rows /= da.max(db).max(1.);
        }
    }
    // Compare random probes into the third table with a sequential pass.
    // On a large intermediate result build both restricted hash tables.
    let probe_cost = 4. * nc.max(2.).log2();
    if right * probe_cost < left {
        return Ok(None);
    }
    let hash = rows.max(1.) * probe_cost > nc;
    Ok(Some(ForeignJoin {
        keys: pairs,
        fixed,
        lookup: hash.then_some(lookup),
    }))
}
