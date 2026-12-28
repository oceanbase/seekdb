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

//! Compare complete append inputs with local joins. Each side of a
//! preserved three-way join uses the same driver leaf, even after pruning.
use super::*;
use crate::physical_planner::join::fractional::variables;
use query::Comparison;
use sql_types::Oid;
use std::collections::BTreeMap;

pub enum Global {
    Outer(Outer),
    Range {
        key: u64,
        op: Comparison,
        outer: Vec<usize>,
        probes: Vec<(usize, Oid)>,
    },
    Star {
        ids: [u64; 3],
        other: Vec<usize>,
        local: Local,
        build_left: bool,
    },
}
pub enum Local {
    Appends {
        left: Vec<usize>,
        right: Vec<usize>,
        build_left: bool,
    },
    Aligned(Vec<(usize, bool)>),
}
pub struct Group {
    pub driver: usize,
    pub sides: [(usize, Method); 2],
}
pub enum Method {
    Hash(bool),
    Loop,
    Index(Oid),
}

enum Request {
    Outer(Outer),
    Range { ids: [u64; 2], op: Comparison },
    Star { ids: [u64; 3] },
}

impl Request {
    fn choose<C: Statistics>(
        catalog: &C,
        node: &LogicalOperator<'_>,
        filters: &[Predicate],
        targets: &[query::TargetEntry<'_>],
    ) -> Option<Self> {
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
            return None;
        };
        if !on_probes.is_empty() || targets.iter().any(|t| whole_row(&t.expression)) {
            return None;
        }
        if *kind == JoinKind::Left
            && catalog.join_methods().nested_loop
            && catalog.index_scans_enabled()
            && filters.is_empty()
            && plain_scan(left) == Some(0)
            && plain_scan(right) == Some(1)
        {
            let [
                Predicate::Compare {
                    operator,
                    left: Expr::Column(ColumnRef::Column(a)),
                    right: Expr::Column(ColumnRef::Column(b)),
                    ..
                },
            ] = conditions.as_slice()
            else {
                return None;
            };
            if !a.column_type.sql_type.is_signed_integer()
                || a.column_type.sql_type != b.column_type.sql_type
            {
                return None;
            }
            use Comparison::*;
            let op = access::key_comparison(*operator)?;
            let (a, b, op) = match (a.relation.0, b.relation.0) {
                (0, 1) => (
                    a,
                    b,
                    match op {
                        Lt => Gt,
                        Le => Ge,
                        Gt => Lt,
                        Ge => Le,
                        _ => return None,
                    },
                ),
                (1, 0) if matches!(op, Lt | Gt | Le | Ge) => (b, a, op),
                _ => return None,
            };
            return Some(Self::Range {
                ids: [a.catalog_id()?.0, b.catalog_id()?.0],
                op,
            });
        }
        if catalog.join_methods().hash && plain_scan(right) == Some(2) {
            if let Some(path) = Outer::choose(left, *kind, conditions, filters) {
                return Some(Self::Outer(path));
            }
        }
        if !catalog.join_methods().hash || *kind != JoinKind::Inner || plain_scan(right) != Some(2)
        {
            return None;
        }
        let LogicalOperator::Join {
            left: a,
            right: b,
            kind: JoinKind::Inner,
            conditions: prefix,
            on_probes,
            lock: None,
            ..
        } = left.as_ref()
        else {
            return None;
        };
        if plain_scan(a) != Some(0) || plain_scan(b) != Some(1) || !on_probes.is_empty() {
            return None;
        }
        let mut ids = [None; 3];
        for p in prefix.iter().chain(conditions).chain(filters) {
            let [x, y] = variables(p)?;
            let (root, side) = if x.relation.0 == 0 { (x, y) } else { (y, x) };
            if root.relation.0 != 0 || !matches!(side.relation.0, 1 | 2) {
                return None;
            }
            let root_id = root.catalog_id()?.0;
            if ids[0].replace(root_id).is_some_and(|old| old != root_id)
                || ids[side.relation.0].replace(side.catalog_id()?.0).is_some()
            {
                return None;
            }
        }
        Some(Self::Star {
            ids: [ids[0]?, ids[1]?, ids[2]?],
        })
    }
}

fn positions(leaves: Vec<(usize, f32)>) -> Vec<usize> {
    leaves.into_iter().map(|(i, _)| i).collect()
}
fn rows(leaves: &[(usize, f32)]) -> f32 {
    leaves.iter().map(|(_, n)| n).sum()
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    targets: &[query::TargetEntry<'_>],
) -> Result<Option<Arc<Global>>, C::Error> {
    let Some(request) = Request::choose(catalog, node, filters, targets) else {
        return Ok(None);
    };
    let path = match request {
        Request::Outer(path) => {
            let Some(outer) = path.plan(catalog, node)? else {
                return Ok(None);
            };
            Global::Outer(outer)
        }
        Request::Range { ids: [key, b], op } => {
            let [left, right] = scans(catalog, node)?;
            let outer = positions(catalog.probe_leaves(left, right)?);
            if outer.is_empty() {
                return Ok(None);
            }
            let mut probes = Vec::new();
            for (position, _) in catalog.probe_leaves(right, left)? {
                let Some(index) = catalog.leaf_statistics(right, position, b)?.1 else {
                    return Ok(None);
                };
                probes.push((position, index));
            }
            if probes.is_empty() {
                return Ok(None);
            }
            Global::Range {
                key,
                op,
                outer,
                probes,
            }
        }
        Request::Star { ids } => {
            let [first, second, right] = scans(catalog, node)?;
            let [a, b, c] = ids;
            if !catalog
                .aligned_leaves([first, second], Keys::Columns([a, b]), i64::MIN..=i64::MAX)?
                .is_empty()
            {
                return Ok(None);
            }
            let other = catalog.probe_leaves(second, first)?;
            if other.is_empty() {
                return Ok(None);
            }
            let count = rows(&other);
            let pairs = catalog.aligned_leaves(
                [first, right],
                Keys::Columns([a, c]),
                i64::MIN..=i64::MAX,
            )?;
            let (local, estimate) = if pairs.is_empty() {
                let l = catalog.probe_leaves(first, right)?;
                let r = catalog.probe_leaves(right, first)?;
                let (n, m) = (rows(&l), rows(&r));
                if l.is_empty() || r.is_empty() || count < m {
                    return Ok(None);
                }
                (
                    Local::Appends {
                        left: positions(l),
                        right: positions(r),
                        build_left: n < m,
                    },
                    n.min(m),
                )
            } else {
                let mut total = 0.;
                let leaves = pairs
                    .into_iter()
                    .map(
                        |Leaves {
                             position,
                             rows: [n, m],
                         }| {
                            total += n.min(m);
                            (position, n < m)
                        },
                    )
                    .collect();
                (Local::Aligned(leaves), total)
            };
            Global::Star {
                ids,
                other: positions(other),
                local,
                build_left: estimate <= count,
            }
        }
    };
    Ok(Some(Arc::new(path)))
}

pub struct Outer {
    pub edges: [Vec<[u64; 2]>; 2],
    pub groups: Vec<Group>,
    pub filters: Vec<Predicate>,
    pub inner: bool,
    pub full: bool,
    pub post: Vec<Predicate>,
    pub tests: [Vec<Predicate>; 2],
}

fn keys(tests: &[Predicate], side: usize) -> Option<Vec<[u64; 2]>> {
    if tests.is_empty() {
        return None;
    }
    tests
        .iter()
        .map(|p| {
            let [a, b] = variables(p)?;
            let (l, r) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
            if l.relation.0 != 0 || r.relation.0 != side {
                return None;
            }
            Some([l.catalog_id()?.0, r.catalog_id()?.0])
        })
        .collect()
}

impl Outer {
    fn choose(
        left: &LogicalOperator<'_>,
        kind: JoinKind,
        conditions: &[Predicate],
        filters: &[Predicate],
    ) -> Option<Self> {
        let LogicalOperator::Join {
            left: a,
            right: b,
            conditions: first,
            kind: JoinKind::Left,
            on_probes,
            lock: None,
            ..
        } = left
        else {
            return None;
        };
        if !matches!(kind, JoinKind::Left | JoinKind::Inner | JoinKind::Full)
            || plain_scan(a) != Some(0)
            || plain_scan(b) != Some(1)
            || !on_probes.is_empty()
            || filters.is_empty()
            || !filters.iter().all(|p| {
                if kind == JoinKind::Full {
                    p.is_immutable()
                } else {
                    local_filter(p) == Some(0)
                }
            })
        {
            return None;
        }
        let edges = [keys(first, 1)?, keys(conditions, 2)?];
        if !edges[0]
            .iter()
            .map(|p| p[0])
            .eq(edges[1].iter().map(|p| p[0]))
        {
            return None;
        }
        Some(Self {
            edges,
            groups: vec![],
            filters: if kind == JoinKind::Full {
                vec![]
            } else {
                filters.to_vec()
            },
            full: kind == JoinKind::Full,
            post: if kind == JoinKind::Full {
                filters.to_vec()
            } else {
                vec![]
            },
            inner: kind == JoinKind::Inner,
            tests: [first.clone(), conditions.to_vec()],
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let tables: [_; 3] = scans(catalog, node)?;
        let mut groups = Vec::new();
        for side in 0..2 {
            let routes = &self.edges[side];
            let bounds = query::PartitionJoinBounds {
                preserve: [!self.inner, self.full && side == 1],
                interval: None,
            };
            let pair = [tables[0], tables[1 + side]];
            let mut pairs =
                catalog.join_groups(pair, routes, [&self.filters, &[]], Some(bounds))?;
            if pairs.is_empty() {
                for route in routes {
                    let aligned =
                        catalog.aligned_leaves(pair, Keys::Columns(*route), i64::MIN..=i64::MAX)?;
                    if !aligned.is_empty() {
                        pairs = aligned
                            .into_iter()
                            .map(|p| p.rows.map(|n| vec![(p.position, n)]))
                            .collect();
                        break;
                    }
                }
            }

            let mut matched = Vec::new();
            for [left, right] in pairs {
                let ([(driver, n)], [(position, count)]) = (left.as_slice(), right.as_slice())
                else {
                    return Ok(None);
                };
                matched.push((*driver, *n, (*position, *count)));
            }
            if matched.is_empty() {
                return Ok(None);
            }
            groups.push(matched);
        }
        let last = groups.pop().ok_or(crate::Unsupported)?;
        let mut middle = groups
            .pop()
            .ok_or(crate::Unsupported)?
            .into_iter()
            .map(|(i, _, leaf)| (i, leaf))
            .collect::<BTreeMap<_, _>>();
        for (driver, n, third) in last {
            let Some(second) = middle.remove(&driver) else {
                return Ok(None);
            };
            let rows = filtered_rows(catalog, tables[0], driver, &self.filters, n)?;
            let method = |side: usize, (position, count): (usize, f32)| -> Result<_, C::Error> {
                if !self.full && catalog.join_methods().nested_loop && rows.round() <= 2. {
                    if count <= 1. && !self.inner {
                        return Ok((position, Method::Loop));
                    }
                    if catalog.index_scans_enabled() && self.edges[side].len() == 1 {
                        let key = self.edges[side][0][1];
                        let table = tables[side + 1];
                        if catalog
                            .scan_metadata(table)?
                            .columns
                            .iter()
                            .any(|c| c.id == key && c.column_type.sql_type.is_signed_integer())
                        {
                            if let Some(index) = catalog.leaf_bitmap(table, position, key, false)? {
                                return Ok((position, Method::Index(index)));
                            }
                        }
                    }
                }
                Ok((position, Method::Hash(rows < count)))
            };
            self.groups.push(Group {
                driver,
                sides: [method(0, second)?, method(1, third)?],
            });
        }
        Ok(Some(self))
    }
}
