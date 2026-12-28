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

//! Drive an indexed join from a smaller input on its right. An intervening
//! nullable lookup can move after that input if the new key depends only on
//! preserved rows. A RIGHT JOIN can supply an additional leading parameter
//! while retaining its own unmatched rows outside the reordered subtree.
use super::Requirements;
use crate::{LogicalOperator, ScanBinding, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::Oid;

#[derive(Clone)]
pub struct LookupOrder {
    pub keys: Keys,
    pub first: Oid,
    pub driver: Oid,
    pub positions: Vec<usize>,
    pub optional: Oid,
}

#[derive(Clone)]
pub struct Keys {
    pub probe: (u64, u64),
    pub optional: (u64, u64),
    pub driver: (u64, u64),
    pub parent: Option<(u64, u64)>,
    pub residual: Predicate,
    pub covered: bool,
}

fn edge(p: &Predicate, from: usize, to: usize) -> Option<(u64, u64)> {
    let (v, id) = access::join_equality(p, RelationIndex(to))?;
    if v.relation.0 != from || !v.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some((v.catalog_id()?.0, id))
}
fn needs_heap(e: &Expr, key: u64) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 2 => {
            v.catalog_id().is_none_or(|id| id.0 != key)
        }
        Expr::Subquery { .. } | Expr::Window(_) => true,
        _ => e.any_child(|e| needs_heap(e, key)),
    }
}

fn proof<'a, 's>(
    mut node: &'a LogicalOperator<'s>,
    spec: &Requirements<'_>,
) -> Option<(Keys, Vec<&'a ScanBinding<'s>>)> {
    if !spec.filter.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
    {
        return None;
    }
    let mut joins = vec![];
    let mut scans: Vec<&ScanBinding<'_>> = vec![];
    while let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        if !on_probes.is_empty() || joins.len() >= 4 {
            return None;
        }
        let LogicalOperator::Scan {
            table, lock: None, ..
        } = &**right
        else {
            return None;
        };
        scans.push(table);
        joins.push((*kind, conditions.as_slice()));
        node = left;
    }
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = node
    else {
        return None;
    };
    scans.push(table);
    if scans
        .iter()
        .any(|t| t.sampling.is_some() || t.index_hints.is_some())
    {
        return None;
    }
    scans.reverse();
    joins.reverse();
    let [
        (JoinKind::Inner, [ab]),
        (JoinKind::Left, [x, y]),
        (JoinKind::Inner, [bd]),
        rest @ ..,
    ] = joins.as_slice()
    else {
        return None;
    };
    let parent = match rest {
        [] => None,
        [(JoinKind::Right, [be])] => Some(edge(be, 1, 4)?),
        _ => return None,
    };
    let (optional, residual) = if let Some(pair) = edge(x, 0, 2) {
        (pair, y)
    } else {
        (edge(y, 0, 2)?, x)
    };
    if !residual.is_immutable() {
        return None;
    }
    let mut valid = true;
    residual.clone().substitute_columns(&mut |v, level| {
        valid &= v.relation.0 < 2 && level == 0;
        None
    });
    if !valid {
        return None;
    }
    let covered = !spec
        .projection
        .iter()
        .any(|p| needs_heap(&p.expression, optional.1));
    Some((
        Keys {
            probe: edge(ab, 0, 1)?,
            optional,
            driver: edge(bd, 1, 3)?,
            parent,
            residual: residual.clone(),
            covered,
        },
        scans,
    ))
}

pub(super) fn request<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
) -> Result<Option<LookupOrder>, C::Error> {
    if !catalog.index_scans_enabled() || !catalog.join_methods().nested_loop {
        return Ok(None);
    }
    let Some((path, scans)) = proof(node, spec) else {
        return Ok(None);
    };
    let (Some(rows), Some(driver)) = (
        catalog.estimated_rows(scans[1])?,
        catalog.estimated_rows(scans[3])?,
    ) else {
        return Ok(None);
    };
    let parents = if path.parent.is_some() {
        catalog.estimated_rows(scans[4])?.unwrap_or(rows)
    } else {
        1.0
    };

    if driver * parents >= rows {
        return Ok(None);
    }
    let [a, b, c, ..] = scans.as_slice() else {
        return Ok(None);
    };
    catalog.prepare_access(a, &[])?;
    let keys = [path.probe.0];
    let Some(first) = catalog
        .ordered_access(a, &keys, &keys, true)?
        .filter(|p| p.positions == [0])
    else {
        return Ok(None);
    };
    catalog.prepare_access(c, &[])?;
    let keys = [path.optional.1];
    let Some(optional) = catalog
        .ordered_access(c, &keys, &keys, true)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(None);
    };
    catalog.prepare_access(b, &[])?;
    let (driver, positions) = if let Some((column, _)) = path.parent {
        let keys = [path.driver.0, column];
        let Some(index) = catalog
            .ordered_access(b, &keys, &keys, true)?
            .filter(|p| p.positions.len() == 2)
        else {
            return Ok(None);
        };
        (index.index, index.positions)
    } else {
        let Some(index) = catalog.bitmap_access(b, path.driver.0)? else {
            return Ok(None);
        };
        (index, Vec::new())
    };
    Ok(Some(LookupOrder {
        keys: path,
        first: first.index,
        driver,
        positions,
        optional: optional.index,
    }))
}
