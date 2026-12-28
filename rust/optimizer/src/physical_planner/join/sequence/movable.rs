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

//! Parameterize the preserved scan of an inner join below a LEFT JOIN.
//! Conditions on the completed pair must run inside the right branch:
//! an empty branch still gives the outer tuple its null extension.
use crate::{LogicalOperator, ScanBinding, Statistics, access, logical_plan::logical_scan};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};

#[derive(Clone)]
pub struct Movable {
    pub parent: u64,
    pub index: Option<sql_types::Oid>,
    pub inner_key: Predicate,
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<Movable>, C::Error> {
    let Some((source, column, parent, inner_key)) = request(node, filters) else {
        return Ok(None);
    };
    catalog.prepare_access(source, &[])?;
    let index = catalog.bitmap_access(source, column)?;
    Ok(Some(Movable {
        parent,
        index,
        inner_key,
    }))
}

fn request<'a, 's>(
    node: &'a LogicalOperator<'s>,
    filters: &[Predicate],
) -> Option<(&'a ScanBinding<'s>, u64, u64, Predicate)> {
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            operator,
            right: Expr::SignedInteger { .. },
            ..
        },
    ] = filters
    else {
        return None;
    };
    if v.relation.0 != 0 || access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() || conditions.iter().any(|p| !p.is_immutable()) {
        return None;
    }
    let LogicalOperator::Join {
        left: middle,
        right: last,
        kind: JoinKind::Inner,
        conditions: keys,
        on_probes,
        lock: None,
        ..
    } = &**right
    else {
        return None;
    };
    if !on_probes.is_empty()
        || ![left, middle, last]
            .into_iter()
            .all(|n| logical_scan(n).is_some())
    {
        return None;
    }
    let [eq] = keys.as_slice() else { return None };
    if access::join_equality(eq, RelationIndex(2))?.0.relation.0 != 1 {
        return None;
    }
    let (a, key) = conditions
        .iter()
        .find_map(|p| access::join_equality(p, RelationIndex(1)))?;
    if !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let LogicalOperator::Scan { table, .. } = middle.as_ref() else {
        return None;
    };
    Some((table, key, a.catalog_id()?.0, eq.clone()))
}
