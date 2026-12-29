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

//! Use routing equalities only to find partition groups. Keep the full
//! predicate set and preserve null-extended rows when costing the groups.
use super::*;
use crate::physical_planner::join::fractional::{equality, field};
use query::{ColumnIdentity, Var};
use sql_types::ColumnDesc;

pub struct Input {
    pub fields: Vec<Option<u64>>,
    pub layout: Vec<ColumnDesc>,
    pub filters: Vec<Predicate>,
}

impl Input {
    pub fn bounds(&self, id: u64) -> std::ops::RangeInclusive<i64> {
        match access::index_search_key(&access::search_keys(&self.filters), id, true) {
            Some(crate::physical_planner::scan::IndexKey::SignedRange { lower, upper }) => {
                lower..=upper
            }
            _ => i64::MIN..=i64::MAX,
        }
    }
}

pub fn columns(node: &LogicalOperator<'_>) -> Option<Input> {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !final_outputs.is_empty() {
        return None;
    }
    let (scan, filters) = match input.as_ref() {
        LogicalOperator::Filter { input, predicates }
            if predicates.iter().all(Predicate::is_immutable) =>
        {
            (input.as_ref(), predicates.clone())
        }
        n => (n, vec![]),
    };
    if plain_scan(scan)? != 0 {
        return None;
    }
    let fields = columns
        .iter()
        .map(|item| match &item.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                Some(v.catalog_id().map(|id| id.0))
            }
            Expr::SignedInteger { .. } => Some(None),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let layout = columns
        .iter()
        .map(|item| {
            let ty = item
                .sql_type
                .clone()
                .or_else(|| item.expression.sql_type())?;
            Some(ColumnDesc::new(ty, item.expression.nullable()))
        })
        .collect::<Option<_>>()?;
    Some(Input {
        fields,
        layout,
        filters,
    })
}

pub(super) fn scan<'a, 's>(
    mut node: &'a LogicalOperator<'s>,
) -> Result<&'a ScanBinding<'s>, crate::Unsupported> {
    while let LogicalOperator::Inline { input, .. }
    | LogicalOperator::Project { input, .. }
    | LogicalOperator::Filter { input, .. } = node
    {
        node = input;
    }
    let LogicalOperator::Scan { table, .. } = node else {
        return Err(crate::Unsupported);
    };
    Ok(table)
}

pub enum Plan {
    Empty(Empty),
    Join(Join),
}

pub struct Group {
    pub leaves: [Vec<usize>; 2],
    pub nested: bool,
    pub build_left: bool,
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    targets: &[query::TargetEntry<'_>],
) -> Result<Option<Arc<Plan>>, C::Error> {
    if let Some(empty) = Empty::choose(node, filters) {
        return Ok(empty.plan(catalog, node)?.map(|p| Arc::new(Plan::Empty(p))));
    }
    let Some(join) = Join::choose(node, filters, targets) else {
        return Ok(None);
    };
    Ok(join.plan(catalog, node)?.map(|p| Arc::new(Plan::Join(p))))
}

pub struct Empty {
    pub empty: Input,
    pub keys: Vec<(usize, u64)>,
    pub tail: Option<u64>,
    pub filters: Vec<Predicate>,
    pub leaves: Vec<(usize, bool)>,
}

impl Empty {
    fn choose(node: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<Self> {
        let (pair, tail) = match node {
            LogicalOperator::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
                ..
            } if conditions.is_empty() && on_probes.is_empty() && plain_scan(right) == Some(2) => {
                (left.as_ref(), true)
            }
            _ => (node, false),
        };
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Right | JoinKind::Full,
            conditions,
            on_probes,
            lock: None,
            ..
        } = pair
        else {
            return None;
        };
        if !on_probes.is_empty() || plain_scan(right) != Some(1) {
            return None;
        }
        let empty = columns(left)?;
        if !crate::logical_optimizer::contradiction(&empty.filters) {
            return None;
        }
        let keys = conditions
            .iter()
            .map(|p| {
                let [a, b] = equality(p)?;
                let query::ColumnIdentity::Output(field) = a.identity else {
                    return None;
                };
                empty.fields.get(field.0).copied().flatten()?;
                Some((field.0, b.catalog_id()?.0))
            })
            .collect::<Option<Vec<_>>>()?;
        let key = keys.first()?.1;
        let (tail, filters) = if tail {
            let [link] = filters else {
                return None;
            };
            let (b, c) = access::join_equality(link, RelationIndex(2))?;
            if b.relation.0 != 1 || b.catalog_id()?.0 != key {
                return None;
            }
            (Some(c), vec![])
        } else {
            if !filters.iter().all(|p| local_filter(p) == Some(1)) {
                return None;
            }
            (None, filters.to_vec())
        };
        Some(Self {
            empty,
            keys,
            tail,
            filters,
            leaves: vec![],
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalOperator::Join { left, right, .. } = node else {
            return Ok(None);
        };
        if let Some(key) = self.tail {
            let LogicalOperator::Join { right: second, .. } = left.as_ref() else {
                return Ok(None);
            };
            let tables = [scan(right)?, scan(second)?];
            for table in tables {
                catalog.prepare_access(table, &[])?;
            }
            let pairs = catalog.aligned_leaves(
                tables,
                Keys::Columns([key, self.keys[0].1]),
                i64::MIN..=i64::MAX,
            )?;
            self.leaves = pairs
                .into_iter()
                .map(|p| (p.position, p.rows[0] < p.rows[1]))
                .collect();
        } else {
            let table = scan(right)?;
            let peer = scan(left)?;
            catalog.prepare_access(table, &[])?;
            catalog.prepare_access(peer, &[])?;
            self.leaves = catalog
                .probe_leaves(table, peer)?
                .into_iter()
                .map(|(i, _)| (i, false))
                .collect();
        }
        Ok((!self.leaves.is_empty()).then_some(self))
    }
}
pub struct Join {
    pub projected: Option<[Input; 2]>,
    pub routes: Vec<[u64; 2]>,
    pub keys: Vec<[u64; 2]>,
    pub local: [Vec<Predicate>; 2],
    pub post: Vec<Predicate>,
    pub tests: Vec<Predicate>,
    pub kind: JoinKind,
    pub groups: Vec<Group>,
}

impl Join {
    fn choose(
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
        if !on_probes.is_empty()
            || !matches!(
                kind,
                JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
            )
            || targets.iter().any(|t| whole_row(&t.expression))
        {
            return None;
        }
        let projected = if plain_scan(left) == Some(0) && plain_scan(right) == Some(1) {
            None
        } else if *kind == JoinKind::Full {
            Some([columns(left)?, columns(right)?])
        } else {
            return None;
        };
        let mut local = [vec![], vec![]];
        let mut post = vec![];
        let mut equalities = vec![];
        let mut routes = vec![];
        let mut keys = vec![];
        let mut seen = Vec::<(u64, Var)>::new();
        for (above, tests) in [(false, conditions.as_slice()), (true, filters)] {
            for p in tests {
                // A predicate on a full join sees both NULL-extended sides,
                // even if it mentions columns from only one of them.
                if above && *kind == JoinKind::Full && p.is_immutable() {
                    post.push(p.clone());
                    continue;
                }
                let side = local_filter(p).or_else(|| match p {
                    Predicate::Membership {
                        subject,
                        values,
                        negated: false,
                        ..
                    } if values
                        .iter()
                        .all(|e| !e.depends_on_row() && e.is_immutable())
                        && p.is_immutable() =>
                    {
                        Some(field(subject)?.relation.0)
                    }
                    Predicate::Logical { .. } => {
                        Some(field(access::integer_intervals(p)?.0)?.relation.0)
                    }
                    Predicate::NullTest {
                        row_width: None,
                        operand: Expr::Column(ColumnRef::Column(v)),
                        negated: false,
                    } => Some(v.relation.0),
                    _ => None,
                });
                if let Some(side) = side {
                    if *kind != JoinKind::Inner
                        && !matches!(
                            (kind, side, above),
                            (JoinKind::Left, 0, true)
                                | (JoinKind::Right, 1, true)
                                | (JoinKind::Left, 1, false)
                                | (JoinKind::Right, 0, false)
                        )
                    {
                        return None;
                    }
                    local.get_mut(side)?.push(p.clone());
                    continue;
                }
                if above && *kind != JoinKind::Inner {
                    return None;
                }
                let [l, r] = equality(p)?;
                let id = |i: usize, v: &Var| match (&projected, v.identity) {
                    (None, ColumnIdentity::Catalog(c)) => Some(c.0),
                    (Some(inputs), ColumnIdentity::Output(s)) => {
                        inputs[i].fields.get(s.0).copied().flatten()
                    }
                    _ => None,
                };
                let pair = [id(0, l)?, id(1, r)?];
                routes.push(pair);
                if *kind == JoinKind::Inner && l.column_type.sql_type.is_signed_integer() {
                    if let Some((_, prior)) = seen.iter().find(|(k, _)| *k == pair[0]) {
                        let mut restriction = p.clone();
                        restriction.substitute_columns(&mut |v, _| {
                            (v.relation.0 == 0)
                                .then(|| Expr::Column(ColumnRef::Column(prior.clone())))
                        });
                        local[1].push(restriction);
                        continue;
                    }
                    seen.push((pair[0], r.clone()));
                }
                keys.push(pair);
                equalities.push(p.clone());
            }
        }
        keys.first()?;
        for tests in &mut local {
            // Evaluate simple restrictions before searching a list.
            tests.sort_by_key(|p| match p {
                Predicate::Logical { .. } => 2,
                Predicate::Membership { .. } => 1,
                _ => 0,
            });
        }
        Some(Self {
            projected,
            routes,
            keys,
            local,
            post,
            tests: equalities,
            kind: *kind,
            groups: vec![],
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalOperator::Join { left, right, .. } = node else {
            return Ok(None);
        };
        let tables = [scan(left)?, scan(right)?];
        for table in tables {
            catalog.prepare_access(table, &[])?;
        }
        let tests = match &self.projected {
            Some(inputs) => inputs.each_ref().map(|t| t.filters.as_slice()),
            None => self.local.each_ref().map(Vec::as_slice),
        };
        let keys = &self.keys;
        let preserve = [
            matches!(self.kind, JoinKind::Left | JoinKind::Full),
            matches!(self.kind, JoinKind::Right | JoinKind::Full),
        ];
        let interval = match self.routes.as_slice() {
            [[id, _]] if self.kind == JoinKind::Inner => {
                match access::index_search_key(&access::search_keys(tests[0]), *id, true) {
                    Some(crate::physical_planner::scan::IndexKey::SignedRange { lower, upper }) => {
                        Some((lower, upper))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let bounds = query::PartitionJoinBounds { preserve, interval };
        let mut groups = catalog.join_groups(tables, &self.routes, tests, Some(bounds))?;
        // Identical flat maps normally use the single-key path. With
        // independent join keys the routing equality still proves that
        // the leaves align, but each pair must compare *all* the keys.
        if groups.is_empty() && self.kind == JoinKind::Inner && keys.len() > 1 {
            for &pair in &self.routes {
                let aligned =
                    catalog.aligned_leaves(tables, Keys::Columns(pair), i64::MIN..=i64::MAX)?;
                if !aligned.is_empty() {
                    groups.extend(
                        aligned
                            .into_iter()
                            .map(|p| p.rows.map(|n| vec![(p.position, n)])),
                    );
                    break;
                }
            }
        }
        if groups.is_empty() {
            if self.projected.is_some()
                || !self.post.is_empty()
                || self.routes.len() != 1
                || tests.iter().any(|t| !t.is_empty())
                || !catalog
                    .aligned_leaves(tables, Keys::Columns(self.routes[0]), i64::MIN..=i64::MAX)?
                    .is_empty()
            {
                return Ok(None);
            }

            let [a, b] = tables;
            let left = catalog.probe_leaves(a, b)?;
            let right = catalog.probe_leaves(b, a)?;
            if left.is_empty() || right.is_empty() {
                return Ok(None);
            }
            let n: f32 = left.iter().map(|(_, n)| n).sum();
            let m: f32 = right.iter().map(|(_, n)| n).sum();
            self.groups.push(Group {
                leaves: [left, right].map(positions),
                build_left: n < m,
                nested: false,
            });
            return Ok(Some(self));
        }
        let rows = |side: usize, leaves: &[(usize, f32)]| -> Result<f32, C::Error> {
            let mut total = 0.;
            for &(position, n) in leaves {
                total += estimate(catalog, tables[side], position, tests[side], n)?;
            }
            Ok(total)
        };
        for [a, b] in groups {
            let fewer_scans = a.len() < b.len();
            let scans = a.len() + b.len();
            let scan_cost = scan_cost(&a, tests[0]) + scan_cost(&b, tests[1]);
            let n = rows(0, &a)?;
            let m = rows(1, &b)?;
            let small = match self.kind {
                JoinKind::Left => n.round() <= 1. && m.round() <= 1.,
                // With one outer tuple both methods scan each input once.
                // A loop tests every pair, while a hash probe only rechecks
                // the matching bucket. Break near ties on startup cost.
                JoinKind::Inner if scans == 2 && n <= 1. => {
                    let compare = keys.len() as f32 * 0.0025;
                    let nested = scan_cost + n * m * (0.01 + compare);
                    let hash = scan_cost + (n + m) * compare + n * 0.01 + m * compare * 0.5 + 0.01;
                    nested <= hash * 1.01
                }
                _ => false,
            };

            let nested = small && catalog.join_methods().nested_loop && self.projected.is_none();
            let build_left=                    // Prefer the original orientation when the saved hash
                    // insertions cost less than one percent of the scans.
                    if self.kind == JoinKind::Inner {
                        let work = scan_cost + (n + m) * keys.len() as f32 * 0.0025;
                        (m - n) * 0.01 > work * 0.01
                    } else {
                        n < m || n == m && fewer_scans
                    };
            self.groups.push(Group {
                leaves: [a, b].map(positions),
                nested,
                build_left,
            });
        }
        Ok(Some(self))
    }
}

fn positions(leaves: Vec<(usize, f32)>) -> Vec<usize> {
    leaves.into_iter().map(|(position, _)| position).collect()
}

/// Estimate disjoint intervals from the selected leaf's own histogram.
/// Merge lower and upper bounds before applying the selectivity.
fn estimate<C: Statistics>(
    catalog: &C,
    table: &ScanBinding<'_>,
    position: usize,
    tests: &[Predicate],
    rows: f32,
) -> Result<f32, C::Error> {
    let mut ranges = std::collections::BTreeMap::<u64, Vec<(i64, i64)>>::new();
    let mut other = vec![];
    for test in tests {
        if !matches!(test,Predicate::Compare{operator,..} if operator.operation()==Some(query::Comparison::Eq))
        {
            if let Some((expr, set)) = access::integer_intervals(test) {
                if let Some(id) = field(expr).and_then(|v| v.catalog_id()) {
                    ranges
                        .entry(id.0)
                        .and_modify(|prior| {
                            let mut intersection = vec![];
                            for &(l, h) in prior.iter() {
                                for &(a, b) in &set {
                                    if l <= b && a <= h {
                                        intersection.push((a.max(l), b.min(h)));
                                    }
                                }
                            }
                            *prior = intersection;
                        })
                        .or_insert(set);
                    continue;
                }
            }
        }
        other.push(test.clone());
    }
    let mut count = filtered_rows(catalog, table, position, &other, rows)?;
    for (id, set) in ranges {
        count *= catalog
            .leaf_fraction(table, position, id, &set)?
            .unwrap_or(1. / 3.);
    }
    Ok(count.round().max(1.))
}

fn scan_cost<T>(leaves: &[(T, f32)], tests: &[Predicate]) -> f32 {
    fn operations(p: &Predicate) -> usize {
        match p {
            Predicate::Logical { operands, .. } => operands
                .iter()
                .map(|arg| match arg {
                    Expr::Predicate(child) => operations(child),
                    _ => 1,
                })
                .sum(),
            Predicate::Membership { values, .. } => values.len().div_ceil(2),
            _ => 1,
        }
    }
    let cpu = 0.01 + tests.iter().map(operations).sum::<usize>() as f32 * 0.0025;
    leaves.iter().map(|(_, rows)| 1. + rows * cpu).sum()
}
