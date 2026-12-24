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

//! Search flat inner joins using a shared cost model. Score left-deep orders
//! by estimated intermediate sizes and hash build work. Keep SQL order
//! among ties and remap the bound query before EXPLAIN observes it.
mod pair;
pub mod placement;
pub use pair::reorder_pair;

use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, Query, RangeTableEntry, Source};
use sql_types::Oid;

/// Statistics come from the authorized statement snapshot.
pub trait PlanCatalog {
    type Error;

    fn security_barrier(&self, view: Oid) -> Result<bool, Self::Error>;
    fn analyzed_rows(&self, table: Oid) -> Result<f64, Self::Error>;
    fn has_probe_index(&self, table: Oid, column: &query::Var) -> Result<bool, Self::Error>;
    fn scalar_selectivity(
        &self,
        table: &query::RelationRef<'_>,
        via: Option<Oid>,
        operator: Oid,
        expression: &Expr,
        limit: i64,
    ) -> Result<Option<f64>, Self::Error>;
    fn constant_integer(&self, expression: &Expr) -> Option<i64>;
    fn rows(&self, table: &query::RelationRef<'_>) -> Result<Option<f32>, Self::Error>;
    fn groups(
        &self,
        table: &query::RelationRef<'_>,
        column: u64,
    ) -> Result<Option<f32>, Self::Error>;
}

const DP_LIMIT: usize = 6;

#[derive(Clone, Copy, Default)]
struct Path {
    cost: f64,
    rows: f64,
    last: usize,
}

struct Graph {
    rows: Vec<f64>,
    // A comparison becomes available as soon as both endpoints are joined.
    edges: Vec<Vec<(usize, f64)>>,
}

impl Graph {
    fn extend(&self, path: Path, seen: u64, i: usize) -> Path {
        let n = self.rows[i];
        if seen == 0 {
            return Path {
                cost: 0.,
                rows: n,
                last: i,
            };
        }
        let mut rows = path.rows * n;
        for &(j, selectivity) in &self.edges[i] {
            if seen & (1 << j) != 0 {
                rows *= selectivity;
            }
        }
        let rows = rows.max(1.);
        Path {
            cost: path.cost + n + rows,
            rows,
            last: i,
        }
    }

    fn cost(&self, order: &[usize]) -> f64 {
        let mut path = Path::default();
        let mut seen = 0;
        for &i in order {
            path = self.extend(path, seen, i);
            seen |= 1 << i;
        }
        path.cost
    }

    /// Keep one left-deep prefix per subset. Skip Cartesian steps and
    /// retain the written order if the graph is disconnected or tied.
    fn dynamic(&self) -> Option<Vec<usize>> {
        let n = self.rows.len();
        let full = (1usize << n) - 1;
        let mut paths = vec![None; full + 1];
        paths[0] = Some(Path::default());
        for mask in 0..full {
            let Some(prefix) = paths[mask] else { continue };
            for i in 0..n {
                let bit = 1 << i;
                if mask & bit != 0
                    || (mask != 0 && !self.edges[i].iter().any(|&(j, _)| mask & (1 << j) != 0))
                {
                    continue;
                }
                let next = self.extend(prefix, mask as u64, i);
                let best = &mut paths[mask | bit];
                if next.cost.is_finite() && best.is_none_or(|old| next.cost < old.cost) {
                    *best = Some(next);
                }
            }
        }
        let mut order: Vec<_> = (0..n).collect();
        if paths[full]?.cost >= self.cost(&order) {
            return None;
        }
        let mut mask = full;
        for index in order.iter_mut().rev() {
            *index = paths[mask]?.last;
            mask ^= 1 << *index;
        }
        Some(order)
    }

    fn genetic(&self) -> Option<Vec<usize>> {
        let n = self.rows.len();
        let original: Vec<_> = (0..n).collect();
        let base = self.cost(&original);
        let mut pool = vec![(base, original.clone())];
        // A local, reproducible stream avoids consuming SQL random() state.
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut pick = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % limit
        };
        let size = (2 * n).min(40);
        for i in 1..size {
            let mut tour = original.clone();
            if i == 1 {
                tour.reverse();
            } else {
                for j in (1..n).rev() {
                    tour.swap(j, pick(j + 1));
                }
            }
            pool.push((self.cost(&tour), tour));
        }
        pool.sort_by(|a, b| a.0.total_cmp(&b.0));
        if n > 2 {
            for _ in 0..size * 6 {
                let a = &pool[pick(size).min(pick(size))].1;
                let b = &pool[pick(size).min(pick(size))].1;
                let mut child = a[..1 + pick(n - 1)].to_vec();
                let prefix = child.iter().fold(0u64, |bits, &i| bits | 1 << i);
                child.extend(b.iter().copied().filter(|&i| prefix & (1 << i) == 0));
                if pick(4) == 0 {
                    child.swap(pick(n), pick(n));
                }
                let cost = self.cost(&child);
                let pos = pool.partition_point(|p| p.0 <= cost);
                if pos < size && !pool.iter().any(|p| p.1 == child) {
                    pool.insert(pos, (cost, child));
                    pool.pop();
                }
            }
        }
        (pool[0].0 < base).then(|| pool.remove(0).1)
    }
}

/// Accept a comma list or a left-deep sequence of plain INNER JOINs.
/// USING keys, row locks and outer joins all impose extra constraints.
fn boundaries(q: &Query<'_>, limit: usize) -> Option<Vec<usize>> {
    let n = q.relations.len();
    if q.sources.roots.len() == n
        && q.sources
            .roots
            .iter()
            .enumerate()
            .all(|(i, &id)| matches!(q.sources.get(id),Some(Source::Table(index)) if index.0==i))
    {
        return Some(vec![]);
    }
    if n > limit {
        return None;
    }
    let mut joins = vec![];
    let mut id = q.sources.root_id()?;
    for i in (1..n).rev() {
        let pos = q.sources.nodes.iter().position(|(key, _)| *key == id)?;
        let Source::Join {
            kind: JoinKind::Inner,
            left,
            right,
            keys,
            using_alias: None,
            ..
        } = &q.sources.nodes[pos].1
        else {
            return None;
        };
        if !keys.is_empty()
            || !matches!(q.sources.get(*right),Some(Source::Table(index)) if index.0==i)
        {
            return None;
        }
        joins.push(pos);
        id = *left;
    }
    joins.reverse();
    matches!(q.sources.get(id),Some(Source::Table(index)) if index.0==0).then_some(joins)
}

pub fn reorder<C: PlanCatalog>(
    catalog: &C,
    q: &mut Query<'_>,
    threshold: Option<usize>,
    limit: usize,
) -> Result<(), C::Error> {
    let n = q.relations.len();
    let genetic = threshold.is_some_and(|min| (min..=64).contains(&n));
    // Two-input plans already have a specialized index-aware search.
    if (!genetic && (!(3..=DP_LIMIT).contains(&n) || n > limit))
        || n < 2
        || q.options.straight_join
        || q.locks_rows()
        || !q.subqueries.is_empty()
        || q.grouping.is_some()
        || !q.having.is_empty()
        || !q.order.is_empty()
        || q.limit.is_some()
        || q.set.is_some()
        || q.options.distinct
        || !q.common_tables.is_empty()
        || !q.hints.items.is_empty()
        || !q.named_window_columns.is_empty()
        || q.projection.iter().any(
            |t| !matches!(&t.expression, Expr::Column(ColumnRef::Column(v)) if v.relation.0 < n),
        )
    {
        return Ok(());
    }
    let Some(joins) = boundaries(q, limit) else {
        return Ok(());
    };
    let mut tests: Vec<_> = q.filter.iter().collect();
    for &i in &joins {
        if let Source::Join { conditions, .. } = &q.sources.nodes[i].1 {
            tests.extend(conditions);
        }
    }
    if tests.len() > n * 4 {
        return Ok(());
    }
    let mut tables = vec![];
    let mut graph = Graph {
        rows: vec![],
        edges: vec![vec![]; n],
    };
    for entry in &q.relations {
        let RangeTableEntry::Table(t) = entry else {
            return Ok(());
        };
        if t.sampling.is_some()
            || t.snapshot.is_some()
            || t.index_hints.is_some()
            || t.partitions.is_some()
        {
            return Ok(());
        }
        let Some(rows) = catalog.rows(t)?.filter(|n| n.is_finite() && *n >= 0.) else {
            return Ok(());
        };
        tables.push(t);
        graph.rows.push(f64::from(rows.max(1.)));
    }
    for test in tests {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        } = test
        else {
            return Ok(());
        };
        let (i, j) = (a.relation.0, b.relation.0);
        if i >= n || j >= n || i == j || !test.is_immutable() {
            return Ok(());
        }
        let comparison = crate::access::key_comparison(*operator);
        if !genetic
            && (comparison != Some(Comparison::Eq)
                || a.column_type.sql_type != b.column_type.sql_type
                || !a.column_type.sql_type.is_signed_integer())
        {
            return Ok(());
        }
        let selectivity = match comparison {
            Some(Comparison::Eq) => {
                let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
                    return Ok(());
                };
                let distinct = |i: usize, id| -> Result<f64, C::Error> {
                    Ok(catalog
                        .groups(tables[i], id)?
                        .map(f64::from)
                        .unwrap_or(graph.rows[i].min(200.))
                        .max(1.))
                };
                1. / distinct(i, x.0)?.max(distinct(j, y.0)?)
            }
            Some(Comparison::Ne) => 0.99,
            Some(Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge) => 1. / 3.,
            _ => return Ok(()),
        };
        graph.edges[i].push((j, selectivity));
        graph.edges[j].push((i, selectivity));
    }
    let order = if genetic {
        graph.genetic()
    } else {
        graph.dynamic()
    };
    let Some(order) = order else {
        return Ok(());
    };
    let mut positions = vec![0; n];
    for (i, &id) in order.iter().enumerate() {
        positions[id] = i;
    }
    let mut tables: Vec<_> = q.relations.drain(..).enumerate().collect();
    tables.sort_unstable_by_key(|(i, _)| positions[*i]);
    q.relations.extend(tables.into_iter().map(|(_, t)| t));
    let mut remap = |mut v: query::Var, _: usize| {
        v.relation.0 = positions[v.relation.0];
        Some(Expr::Column(ColumnRef::Column(v)))
    };
    for target in &mut q.projection {
        target.expression.substitute_columns(&mut remap);
    }
    for test in &mut q.filter {
        test.substitute_columns(&mut remap);
    }
    // An ON condition must not read a future table. Place it on the
    // first join at which both inputs are available in the new order.
    let mut moved = vec![];
    for &i in &joins {
        if let Source::Join { conditions, .. } = &mut q.sources.nodes[i].1 {
            moved.append(conditions);
        }
    }
    for mut test in moved {
        test.substitute_columns(&mut remap);
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            ..
        } = &test
        else {
            unreachable!()
        };
        let pos = joins[a.relation.0.max(b.relation.0) - 1];
        if let Source::Join { conditions, .. } = &mut q.sources.nodes[pos].1 {
            conditions.push(test);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_searches_avoid_an_expensive_first_join() {
        let graph = Graph {
            rows: vec![1000., 1000., 2.],
            edges: vec![vec![(1, 1.)], vec![(0, 1.), (2, 0.001)], vec![(1, 0.001)]],
        };
        for order in [graph.dynamic(), graph.genetic()] {
            let order = order.unwrap();
            assert_eq!(order[2], 0);
            assert!(graph.cost(&order) < graph.cost(&[0, 1, 2]));
        }
    }

    #[test]
    fn small_search_retains_ties_and_disconnected_inputs() {
        let mut graph = Graph {
            rows: vec![10.; 3],
            edges: vec![vec![(1, 0.1)], vec![(0, 0.1), (2, 0.1)], vec![(1, 0.1)]],
        };
        assert!(graph.dynamic().is_none());
        graph.edges[1].pop();
        graph.edges[2].clear();
        graph.rows[2] = 10000.;
        assert!(graph.dynamic().is_none());
    }
}
