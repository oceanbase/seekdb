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

//! Choose partition joins for the consuming projection. The logical
//! relation indices identify the inputs even when a projection renames keys.
use super::*;
use crate::physical_planner::join::{fractional::equality, projection::Requirements};
use sql_types::Oid;

#[derive(Clone, Default)]
pub struct JoinPaths {
    pub outer: Option<Arc<projected::Projected>>,
    pub global: Option<Arc<global::Global>>,
    pub levels: Option<Arc<levels::Plan>>,
    pub computed: Option<Arc<computed::Computed>>,
    pub aligned: Option<Arc<Aligned>>,
    pub derived: Option<Arc<derived::Probe>>,
    pub external: Option<Arc<External>>,
    pub full: Option<Arc<Full>>,
    pub grouped: Option<Arc<Grouped>>,
}

pub struct Full {
    pub keys: Vec<u64>,
    pub leaves: Vec<Vec<usize>>,
}

pub struct External {
    pub ids: [u64; 3],
    pub filter_count: usize,
    pub leaves: Vec<(usize, usize, Oid)>,
}

pub enum Grouped {
    Record(Vec<usize>),
    Reduced(Vec<(usize, bool)>),
    Merge(Vec<usize>),
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    startup: bool,
) -> Result<Option<Box<JoinPaths>>, C::Error> {
    let methods = catalog.join_methods();
    if !methods.partitionwise {
        return Ok(None);
    }
    let filter = spec.filter;
    let columns = spec.projection;
    let partitions = if methods.hash && !startup {
        Aligned::select(catalog, node, filter, !spec.group_keys.is_empty(), columns)?
    } else {
        None
    };
    let outer = { projected::select(catalog, node, filter, !spec.group_keys.is_empty())? };
    let global = if !startup {
        global::select(catalog, node, filter, columns)?
    } else {
        None
    };
    let levels = if methods.hash && !startup {
        levels::select(catalog, node, filter, columns)?
    } else {
        None
    };
    let computed = {
        computed::Computed::select(
            catalog,
            node,
            filter,
            !spec.group_keys.is_empty() && spec.group_sets.is_empty(),
            startup,
            partitions.is_some(),
        )?
    };
    let full = if methods.hash && filter.iter().all(Predicate::is_immutable) {
        full(catalog, node)?.map(Arc::new)
    } else {
        None
    };
    let external = if methods.hash
        && methods.nested_loop
        && catalog.index_scans_enabled()
        && catalog.covering_scans_enabled()
    {
        external(catalog, node, filter)?.map(Arc::new)
    } else {
        None
    };
    let derived = if methods.nested_loop
        && catalog.index_scans_enabled()
        && filter.iter().all(Predicate::is_immutable)
    {
        derived::select(catalog, node, spec)?.map(Arc::new)
    } else {
        None
    };
    let grouped = grouped(catalog, node, spec)?.map(Arc::new);
    if outer.is_none()
        && global.is_none()
        && levels.is_none()
        && computed.is_none()
        && partitions.is_none()
        && full.is_none()
        && external.is_none()
        && derived.is_none()
        && grouped.is_none()
    {
        return Ok(None);
    }
    Ok(Some(Box::new(JoinPaths {
        outer,
        global,
        levels,
        computed,
        aligned: partitions,
        external,
        full,
        derived,
        grouped,
    })))
}

fn edge<'a, 'sql>(
    n: &'a LogicalOperator<'sql>,
    side: usize,
) -> Option<(&'a LogicalOperator<'sql>, &'a [Predicate])> {
    let LogicalOperator::Join {
        kind: JoinKind::Inner,
        left,
        right,
        conditions,
        lock: None,
        on_probes,
        ..
    } = n
    else {
        return None;
    };
    if plain_scan(right) != Some(side) || !on_probes.is_empty() {
        return None;
    }
    Some((left, conditions))
}

fn request(n: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<([u64; 3], usize)> {
    let (abc, tests) = edge(n, 3)?;
    if !tests.is_empty() || !filters.iter().all(Predicate::is_immutable) {
        return None;
    }
    let (ab, [bc]) = edge(abc, 2)? else {
        return None;
    };
    let (a, [ab]) = edge(ab, 1)? else { return None };
    let (left, mid) = access::join_equality(ab, RelationIndex(1))?;
    let (link, right) = access::join_equality(bc, RelationIndex(2))?;
    if plain_scan(a) != Some(0)
        || left.relation.0 != 0
        || link.relation.0 != 1
        || link.catalog_id()?.0 != mid
        || !left.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    Some(([left.catalog_id()?.0, mid, right], filters.len()))
}

fn external<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<External>, C::Error> {
    let Some((ids, filter_count)) = request(node, filters) else {
        return Ok(None);
    };
    let [a, b, c] = ids;
    let [left, middle, right, _] = scans(catalog, node)?;
    let pairs =
        catalog.aligned_leaves([left, right], Keys::Columns([a, c]), i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let second =
        catalog.aligned_leaves([left, middle], Keys::Columns([a, b]), i64::MIN..=i64::MAX)?;
    if pairs.len() != second.len() {
        return Ok(None);
    }
    let mut leaves = Vec::with_capacity(pairs.len());
    for (pair, probe) in pairs.into_iter().zip(second) {
        let Some(index) = catalog.leaf_covering(middle, probe.position, &[b])? else {
            return Ok(None);
        };
        if index.fetch_heap || index.positions != [0] {
            return Ok(None);
        }
        leaves.push((pair.position, probe.position, index.index));
    }
    Ok(Some(External {
        ids,
        filter_count,
        leaves,
    }))
}

fn reduced(node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> bool {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Right,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    let [
        Predicate::Compare {
            operator,
            left: a,
            right: b,
            ..
        },
    ] = conditions.as_slice()
    else {
        return false;
    };
    let text = |e: &Expr| {
        matches!(e,Expr::Column(ColumnRef::Column(v)) if v.column_type.sql_type.oid()==sql_types::Oid::TEXT
        && v.column_type.sql_type.text_collation()==Some(charset::TextCollation::C))
    };
    plain_scan(left) == Some(0)
        && plain_scan(right) == Some(1)
        && on_probes.is_empty()
        && access::key_comparison(*operator) == Some(query::Comparison::Eq)
        && text(a)
        && text(b)
        && spec.group_keys.len() == 2
        && spec.group_sets.is_empty()
        && spec.filter.len() == 1
        && spec.filter[0].is_immutable()
}

fn record(node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> bool {
    matches!(node,LogicalOperator::Join {left,right,kind:JoinKind::Inner,conditions,on_probes,lock:None, .. }
        if plain_scan(left)==Some(0)&&plain_scan(right)==Some(1)&&on_probes.is_empty()&&conditions.is_empty())
        && spec.filter.len() == 2
        && spec.filter.iter().any(|p| p.any_child(whole_row))
}

fn grouped<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
) -> Result<Option<Grouped>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        ..
    } = node
    else {
        return Ok(None);
    };
    if plain_scan(left) != Some(0) || plain_scan(right) != Some(1) {
        return Ok(None);
    }
    let methods = catalog.join_methods();
    let reduced = methods.hash && catalog.hash_aggregation_enabled() && reduced(node, spec);
    let record = methods.merge
        && !methods.hash
        && !methods.nested_loop
        && catalog.sort_enabled()
        && spec.group_keys.is_empty()
        && record(node, spec);
    let merge = methods.merge
        && !methods.hash
        && *kind == JoinKind::Full
        && !spec.group_keys.is_empty()
        && spec.filter.iter().all(Predicate::is_immutable)
        && catalog.partition_aggregation_enabled();
    if !(reduced || record || merge) {
        return Ok(None);
    }
    let tables = scans(catalog, node)?;
    for p in conditions.iter().chain(spec.filter) {
        let Some([a, b]) = equality(p) else { continue };
        let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
            continue;
        };
        let leaves =
            catalog.aligned_leaves(tables, Keys::Columns([x.0, y.0]), i64::MIN..=i64::MAX)?;
        if leaves.is_empty() {
            continue;
        }
        return Ok(Some(if reduced {
            Grouped::Reduced(
                leaves
                    .into_iter()
                    .map(|p| (p.position, p.rows[0] / 3. < p.rows[1]))
                    .collect(),
            )
        } else if record {
            Grouped::Record(leaves.into_iter().map(|p| p.position).collect())
        } else {
            Grouped::Merge(leaves.into_iter().map(|p| p.position).collect())
        }));
    }
    Ok(None)
}

/// A coalesced key of a prefix must include every preceding unmatched side.
fn prefix(expr: &Expr, keys: &[u64]) -> bool {
    match (expr, keys) {
        (Expr::Column(ColumnRef::Column(v)), [id]) => {
            v.relation.0 == 0 && v.catalog_id().is_some_and(|k| k.0 == *id)
        }
        (Expr::Coalesce { operands, .. }, [prior @ .., last]) => {
            matches!(operands.as_ref(),[first,Expr::Column(ColumnRef::Column(v))]
            if v.relation.0==prior.len()&&v.catalog_id().is_some_and(|k|k.0==*last)&&prefix(first,prior))
        }
        _ => false,
    }
}

fn full<C: Statistics>(
    catalog: &mut C,
    mut node: &LogicalOperator<'_>,
) -> Result<Option<Full>, C::Error> {
    let mut steps = Vec::new();
    while let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Full,
        conditions,
        lock: None,
        on_probes,
        ..
    } = node
    {
        let LogicalOperator::Scan { table, .. } = right.as_ref() else {
            return Ok(None);
        };
        if plain_scan(right).is_none() || !on_probes.is_empty() || conditions.is_empty() {
            return Ok(None);
        }
        steps.push((table, conditions));
        node = left;
    }
    if steps.len() < 2 || plain_scan(node) != Some(0) {
        return Ok(None);
    }
    let LogicalOperator::Scan { table: first, .. } = node else {
        return Ok(None);
    };
    let mut paths: Vec<Vec<u64>> = vec![];
    let mut leaves: Vec<Vec<usize>> = Vec::new();
    for (index, (table, tests)) in steps.into_iter().rev().enumerate() {
        if index > 0 && tests.len() != paths.len() {
            return Ok(None);
        }
        for (key, test) in tests.iter().enumerate() {
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = test
            else {
                return Ok(None);
            };
            if operator.operation() != Some(query::Comparison::Eq)
                || left.sql_type() != right.sql_type()
                || !left.sql_type().is_some_and(|t| t.is_signed_integer())
            {
                return Ok(None);
            }
            let Some((input, v)) = [(left, right), (right, left)]
                .into_iter()
                .find_map(|(a, b)| match b {
                    Expr::Column(ColumnRef::Column(v)) if v.relation.0 == index + 1 => Some((a, v)),
                    _ => None,
                })
            else {
                return Ok(None);
            };
            if index == 0 {
                let Expr::Column(ColumnRef::Column(v)) = input else {
                    return Ok(None);
                };
                let Some(id) = v.catalog_id() else {
                    return Ok(None);
                };
                paths.push(vec![id.0]);
            }
            if !prefix(input, &paths[key]) {
                return Ok(None);
            }
            let Some(id) = v.catalog_id() else {
                return Ok(None);
            };
            paths[key].push(id.0);
        }
        catalog.prepare_access(first, &[])?;
        catalog.prepare_access(table, &[])?;
        let pairs = catalog.aligned_leaves(
            [first, table],
            Keys::Columns([paths[0][0], paths[0][index + 1]]),
            i64::MIN..=i64::MAX,
        )?;
        if pairs.is_empty() || leaves.first().is_some_and(|v| v.len() != pairs.len()) {
            return Ok(None);
        }
        leaves.push(pairs.into_iter().map(|p| p.position).collect());
    }
    Ok(Some(Full {
        keys: paths.remove(0),
        leaves,
    }))
}
