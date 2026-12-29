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

//! Partition paths for lateral joins. Resolve ON columns against the
//! inner projection before assigning slots for the enclosing row.
use super::*;
use crate::physical_planner::join::fractional::equality;
use sql_types::Oid;

pub enum Lateral {
    Scan(Scan),
    Pair(Pair),
    Groups(Groups),
}

pub enum Scan {
    Groups(Vec<[usize; 2]>),
    Sample(Vec<usize>),
    Count {
        leaves: Vec<(usize, Oid)>,
        covering: bool,
    },
}

pub struct Pair {
    pub widths: (usize, usize),
    pub local: Vec<(usize, bool)>,
    pub drivers: Vec<usize>,
    pub probes: Vec<(usize, usize, Oid, Oid)>,
    pub covered: bool,
    pub filtered: Vec<usize>,
}

pub struct Groups {
    pub keys: Vec<[u64; 2]>,
    pub leaves: Vec<[Vec<usize>; 3]>,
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
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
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

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    startup: bool,
) -> Result<Option<Lateral>, C::Error> {
    use LogicalOperator::*;
    let Join {
        left,
        right,
        kind,
        conditions,
        ..
    } = node
    else {
        return Ok(None);
    };
    let Scan {
        table: base,
        lock: None,
        ..
    } = left.as_ref()
    else {
        return Ok(None);
    };
    let Inline {
        input,
        lateral: true,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let keys = conditions
        .iter()
        .map(|p| projected(p, columns))
        .collect::<Option<Vec<_>>>();
    if let Scan { table, .. } | Sample { table, .. } = input.as_ref() {
        if !methods.nested_loop || !methods.partitionwise {
            return Ok(None);
        }
        let Some(keys) = keys else { return Ok(None) };
        if keys.is_empty() {
            return Ok(None);
        }
        catalog.prepare_access(base, &[])?;
        catalog.prepare_access(table, &[])?;
        return Ok(scan(
            catalog,
            [base, table],
            &keys,
            matches!(input.as_ref(), Sample { seed: Some(_), .. }),
        )?
        .map(Lateral::Scan));
    }
    if !methods.hash
        || *kind != JoinKind::Left
        || columns
            .iter()
            .any(|c| c.expression.is_volatile() || c.expression.contains_set_returning_call())
    {
        return Ok(None);
    }
    let Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions: local,
        on_probes,
        lock: None,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let (
        Scan {
            table: l,
            lock: None,
            ..
        },
        Scan {
            table: r,
            lock: None,
            ..
        },
    ) = (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() || local.is_empty() {
        return Ok(None);
    }
    catalog.prepare_access(base, &[])?;
    catalog.prepare_access(l, &[])?;
    catalog.prepare_access(r, &[])?;
    if local.len() > 1 {
        if !methods.partitionwise
            || !methods.nested_loop
            || startup
            || !final_outputs.is_empty()
            || plain_scan(left).is_none()
            || plain_scan(right).is_none()
        {
            return Ok(None);
        }
        let Some(keys) = keys.filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        let Some(routes) = local
            .iter()
            .map(|p| {
                let [a, b] = equality(p)?;
                Some([a.catalog_id()?.0, b.catalog_id()?.0])
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let early = filters
            .iter()
            .filter(|p| local_filter(p) == Some(0))
            .cloned()
            .collect::<Vec<_>>();
        let probes = catalog.join_groups([base, l], &keys, [&early, &[]], None)?;
        if probes.is_empty() {
            return Ok(None);
        }
        let pairs = catalog.join_groups([l, r], &routes, [&[], &[]], None)?;
        if pairs.len() != probes.len() {
            return Ok(None);
        }
        let mut leaves = Vec::new();
        for ([sources, matched], [build, probe]) in probes.into_iter().zip(pairs) {
            if !matched.iter().map(|p| p.0).eq(build.iter().map(|p| p.0)) {
                return Ok(None);
            }
            leaves.push([sources, build, probe].map(|g| g.into_iter().map(|(i, _)| i).collect()));
        }
        return Ok(Some(Lateral::Groups(
            crate::physical_planner::partition::lateral::Groups {
                keys: routes,
                leaves,
            },
        )));
    }
    let widths = (
        catalog.scan_metadata(l)?.column_ids.len(),
        catalog.scan_metadata(r)?.column_ids.len(),
    );
    let filtered = if startup {
        vec![]
    } else {
        catalog
            .probe_leaves(l, r)?
            .into_iter()
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    };
    let mut pair = crate::physical_planner::partition::lateral::Pair {
        widths,
        local: vec![],
        drivers: vec![],
        probes: vec![],
        covered: false,
        filtered,
    };
    if methods.partitionwise {
        if let Some([a, b]) = equality(&local[0]) {
            let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
                return Ok(None);
            };
            let local =
                catalog.aligned_leaves([l, r], Keys::Columns([x.0, y.0]), i64::MIN..=i64::MAX)?;
            if !local.is_empty() {
                pair.drivers = catalog
                    .probe_leaves(base, l)?
                    .into_iter()
                    .map(|(i, _)| i)
                    .collect();
                if !pair.drivers.is_empty() {
                    pair.local = local
                        .iter()
                        .map(|p| (p.position, p.rows[0] < p.rows[1]))
                        .collect();
                }
                if let Some([key]) = keys.as_deref() {
                    if !startup
                        && key[1] == x.0
                        && methods.nested_loop
                        && catalog.index_scans_enabled()
                    {
                        let pairs = catalog.aligned_leaves(
                            [base, l],
                            Keys::Columns(*key),
                            i64::MIN..=i64::MAX,
                        )?;
                        if pairs.len() == local.len() {
                            for (p, other) in pairs.into_iter().zip(local) {
                                let (Some(li), Some(ri)) = (
                                    catalog.leaf_statistics(l, p.position, x.0)?.1,
                                    catalog.leaf_statistics(r, other.position, y.0)?.1,
                                ) else {
                                    pair.probes.clear();
                                    break;
                                };
                                pair.probes.push((p.position, other.position, li, ri));
                            }
                            pair.covered = catalog.covering_scans_enabled()
                                && columns.iter().all(|c| {
                                    fn covered(expr: &Expr, key: query::CatalogColumnId) -> bool {
                                        if let Expr::Column(ColumnRef::Column(v)) = expr {
                                            return v.relation.0 != 0
                                                || v.catalog_id() == Some(key);
                                        }
                                        !expr.any_child(|e| !covered(e, key))
                                    }
                                    covered(&c.expression, x)
                                });
                        }
                    }
                }
            }
        }
    }
    Ok(
        (!pair.local.is_empty() || !pair.probes.is_empty() || pair.filtered.len() >= 2)
            .then_some(Lateral::Pair(pair)),
    )
}

fn scan<C: Statistics>(
    catalog: &C,
    tables: [&ScanBinding<'_>; 2],
    keys: &[[u64; 2]],
    sample: bool,
) -> Result<Option<Scan>, C::Error> {
    if keys.len() > 1 {
        let groups = catalog.join_groups(tables, keys, [&[], &[]], None)?;
        if groups.is_empty() || groups.iter().flatten().any(|side| side.len() != 1) {
            return Ok(None);
        }
        return Ok(Some(Scan::Groups(
            groups.into_iter().map(|[a, b]| [a[0].0, b[0].0]).collect(),
        )));
    }
    let pairs = catalog.aligned_leaves(tables, Keys::Columns(keys[0]), i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(None);
    }
    if sample {
        return Ok(Some(Scan::Sample(
            pairs.into_iter().map(|p| p.position).collect(),
        )));
    }
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let mut leaves = vec![];
    for p in pairs {
        let Some(index) = catalog
            .leaf_statistics(tables[1], p.position, keys[0][1])?
            .1
        else {
            return Ok(None);
        };
        leaves.push((p.position, index));
    }
    Ok(Some(Scan::Count {
        leaves,
        covering: catalog.covering_scans_enabled(),
    }))
}
