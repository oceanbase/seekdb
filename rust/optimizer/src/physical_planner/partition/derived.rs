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

//! Choose partition probes through derived projections. Resolve the
//! projected equality to its original scan before comparing leaf costs.
use super::*;
use crate::physical_planner::{
    join::{fractional::equality, projection::Requirements},
    scan::OrderedIndex,
};
use sql_types::Oid;

pub enum Probe {
    Single(Vec<(usize, Oid)>),
    Pair {
        widths: (usize, usize),
        method: Pair,
    },
    Ordered(Ordered),
}

pub enum Pair {
    Associate(Vec<Association>),
    Nested(Vec<Lookup>),
}

pub struct Association {
    pub position: usize,
    pub point: Oid,
}

pub struct Lookup {
    pub position: usize,
    pub driver: usize,
    pub point: Oid,
    pub covering: OrderedIndex,
    pub nested: bool,
}

pub struct Ordered {
    pub column: u64,
    pub number: i64,
    pub driver: usize,
    pub index: Oid,
    pub leaves: Vec<Stream>,
}
pub struct Stream {
    pub position: usize,
    pub indexes: [Oid; 2],
    pub probe: bool,
}

fn keys(test: &Predicate) -> Option<[u64; 2]> {
    let [a, b] = equality(test)?;
    Some([a.catalog_id()?.0, b.catalog_id()?.0])
}

fn projected(test: &Predicate, columns: &[query::TargetEntry<'_>]) -> Option<[u64; 2]> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(l)),
        right: Expr::Column(ColumnRef::Column(r)),
        ..
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || l.column_type.sql_type != r.column_type.sql_type
    {
        return None;
    }
    let (a, b) = if l.relation.0 == 0 { (l, r) } else { (r, l) };
    if a.relation.0 != 0 || b.relation.0 != 1 {
        return None;
    }
    let query::ColumnIdentity::Output(field) = b.identity else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(base)) = &columns.get(field.0)?.expression else {
        return None;
    };
    if base.relation.0 != 0 {
        return None;
    }
    Some([a.catalog_id()?.0, base.catalog_id()?.0])
}

fn constant(test: &Predicate) -> Option<(u64, i64)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (v, n) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { value, .. })
        | (Expr::SignedInteger { value, .. }, Expr::Column(ColumnRef::Column(v))) => (v, *value),
        _ => return None,
    };
    Some((v.catalog_id()?.0, n))
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
) -> Result<Option<Probe>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !matches!(kind, JoinKind::Left | JoinKind::Inner)
        || plain_scan(left) != Some(0)
        || !on_probes.is_empty()
    {
        return Ok(None);
    }
    let LogicalOperator::Scan { table: target, .. } = left.as_ref() else {
        return Ok(None);
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let LogicalOperator::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    if !final_outputs.is_empty() || !columns.iter().all(|c| c.expression.is_immutable()) {
        return Ok(None);
    }
    let (source, filters) = match input.as_ref() {
        LogicalOperator::Filter { input, predicates }
            if predicates.iter().all(Predicate::is_immutable) =>
        {
            (input.as_ref(), predicates.as_slice())
        }
        n => (n, &[][..]),
    };
    let methods = catalog.join_methods();
    let equality = match conditions.as_slice() {
        [p] if *kind == JoinKind::Left && p.is_immutable() => projected(p, columns),
        _ => None,
    };
    if plain_scan(source) == Some(0) && !methods.hash && !methods.merge {
        let (Some(keys), LogicalOperator::Scan { table, .. }) = (equality, source) else {
            return Ok(None);
        };
        catalog.prepare_access(target, &[])?;
        catalog.prepare_access(table, &[])?;
        let leaves =
            catalog.aligned_leaves([target, table], Keys::Columns(keys), i64::MIN..=i64::MAX)?;
        let mut probes = Vec::new();
        for leaf in leaves {
            let Some(index) = catalog.leaf_statistics(target, leaf.position, keys[0])?.1 else {
                return Ok(None);
            };
            probes.push((leaf.position, index));
        }
        return Ok((!probes.is_empty()).then_some(Probe::Single(probes)));
    }
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = source
    else {
        return Ok(None);
    };
    if plain_scan(left) != Some(0)
        || plain_scan(right) != Some(1)
        || !on_probes.is_empty()
        || !catalog.covering_scans_enabled()
    {
        return Ok(None);
    }
    let [link] = conditions.as_slice() else {
        return Ok(None);
    };
    let Some([x, y]) = keys(link) else {
        return Ok(None);
    };
    let [base, driver] = scans(catalog, source)?;
    catalog.prepare_access(target, &[])?;
    let tables = [target, base, driver];
    if methods.hash
        && methods.merge
        && !catalog.seqscan_enabled()
        && filters.is_empty()
        && spec.projection.iter().all(|t| t.expression.is_immutable())
        && columns
            .iter()
            .all(|c| !c.expression.contains_set_returning_call())
    {
        if let Some((id, n)) = spec.filter.iter().find_map(constant) {
            if let Some(ordered) = ordered(catalog, tables, [x, y], id, n)? {
                return Ok(Some(Probe::Ordered(ordered)));
            }
        }
    }
    let Some([id, field]) = equality else {
        return Ok(None);
    };
    if x != field || !methods.hash && methods.merge {
        return Ok(None);
    }
    let widths = (
        catalog.scan_metadata(base)?.column_ids.len(),
        catalog.scan_metadata(driver)?.column_ids.len(),
    );
    let pairs =
        catalog.aligned_leaves([target, base], Keys::Columns([id, x]), i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let method = if methods.hash {
        let source = catalog.aligned_leaves(
            [target, driver],
            Keys::Columns([id, y]),
            i64::MIN..=i64::MAX,
        )?;
        if !pairs
            .iter()
            .map(|p| p.position)
            .eq(source.iter().map(|p| p.position))
        {
            return Ok(None);
        }
        let mut leaves = Vec::new();
        for leaf in pairs {
            let Some(point) = catalog.leaf_covering(base, leaf.position, &[x])? else {
                return Ok(None);
            };
            if point.positions != [0] {
                return Ok(None);
            }
            leaves.push(Association {
                position: leaf.position,
                point: point.index,
            });
        }
        Pair::Associate(leaves)
    } else {
        let [filter] = filters else { return Ok(None) };
        let Some((field, _)) = constant(filter) else {
            return Ok(None);
        };
        let Some(text) = spec.filter.iter().find_map(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(v)),
                ..
            } = p
            else {
                return None;
            };
            (v.relation.0 == 0)
                .then(|| v.catalog_id().map(|c| c.0))
                .flatten()
        }) else {
            return Ok(None);
        };
        let others =
            catalog.aligned_leaves([base, driver], Keys::Columns([x, y]), i64::MIN..=i64::MAX)?;
        if pairs.len() != others.len() {
            return Ok(None);
        }
        let mut leaves = Vec::new();
        for (pair, last) in pairs.into_iter().zip(others) {
            let Some(covering) = catalog.leaf_covering(target, pair.position, &[id, text])? else {
                return Ok(None);
            };
            if covering.fetch_heap || covering.positions.len() != 2 {
                return Ok(None);
            }
            let Some(point) = catalog.leaf_covering(base, pair.position, &[x])? else {
                return Ok(None);
            };
            if point.positions != [0] {
                return Ok(None);
            }
            let distinct = catalog
                .leaf_statistics(driver, last.position, field)?
                .0
                .unwrap_or(1.)
                .max(1.);
            let nested = last.rows[1] / distinct <= 2.;
            leaves.push(Lookup {
                position: pair.position,
                driver: last.position,
                point: point.index,
                covering,
                nested,
            });
        }
        Pair::Nested(leaves)
    };
    Ok(Some(Probe::Pair { widths, method }))
}

fn ordered<C: Statistics>(
    catalog: &C,
    [target, left, right]: [&ScanBinding<'_>; 3],
    [x, y]: [u64; 2],
    column: u64,
    number: i64,
) -> Result<Option<Ordered>, C::Error> {
    let matches =
        catalog.aligned_leaves([target, left], Keys::Columns([column, x]), number..=number)?;
    let [leaf] = matches.as_slice() else {
        return Ok(None);
    };
    let Some(index) = catalog.leaf_statistics(target, leaf.position, column)?.1 else {
        return Ok(None);
    };
    let pairs =
        catalog.aligned_leaves([left, right], Keys::Columns([x, y]), i64::MIN..=i64::MAX)?;
    if pairs.len() < 2 {
        return Ok(None);
    }
    let mut leaves = Vec::new();
    for Leaves {
        position,
        rows: [n, m],
    } in pairs
    {
        let (Some(a), Some(b)) = (
            catalog.leaf_covering(left, position, &[x])?,
            catalog.leaf_covering(right, position, &[y])?,
        ) else {
            return Ok(None);
        };
        if a.positions != [0] || b.positions != [0] {
            return Ok(None);
        }
        // Compare a binary search per right row with a full left index scan.
        leaves.push(Stream {
            position,
            indexes: [a.index, b.index],
            probe: m * n.max(2.).log2() < 4. * n,
        });
    }
    Ok(Some(Ordered {
        column,
        number,
        driver: leaf.position,
        index,
        leaves,
    }))
}
