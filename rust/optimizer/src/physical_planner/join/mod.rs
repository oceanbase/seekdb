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
//! among ties. The selected layout is bound only after search completes.
pub mod membership;
mod pair;
pub mod partition_exists;
pub mod placement;

use super::{Block, PlanCatalog};
use crate::logical_plan::join::Spine;
use crate::{JoinScope, LogicalPlan};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate};

#[derive(Clone, Copy)]
pub struct Search {
    pub collapse_limit: usize,
    pub geqo_threshold: Option<usize>,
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

/// Search one rewritten block before binding its physical input slots.
pub(super) fn reorder<C: PlanCatalog>(catalog: &C, block: &mut Block<'_>) -> Result<(), C::Error> {
    let n = match block.join_scope {
        JoinScope::Fixed => return Ok(()),
        JoinScope::Comma(n) | JoinScope::Explicit(n) => n,
    };
    let Some(search) = catalog.join_search() else {
        return Ok(());
    };
    if !(2..=64).contains(&n) || !plain_projection(&block.projection, n) {
        return Ok(());
    }
    let mut empty = Vec::new();
    let (node, filters) = match &mut block.input {
        LogicalPlan::Filter { input, predicates } => (input.as_mut(), predicates),
        input => (input, &mut empty),
    };
    if block.join_scope == JoinScope::Comma(2) && search.collapse_limit >= 2 && !filters.is_empty()
    {
        if let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            lock: None,
            conditions,
            on_probes,
        } = node
        {
            if conditions.is_empty() && on_probes.is_empty() {
                pair::reorder(catalog, left, right, &mut block.projection, filters)?;
            }
        }
    }
    let genetic = search.geqo_threshold.is_some_and(|min| min <= n);
    // GEQO may search a comma list even when explicit joins cannot be flattened.
    if (!genetic && !(3..=DP_LIMIT).contains(&n))
        || (n > search.collapse_limit
            && (!genetic || matches!(block.join_scope, JoinScope::Explicit(_))))
    {
        return Ok(());
    }
    let Some(spine) = Spine::borrow(node, n) else {
        return Ok(());
    };
    let Some(graph) = spine.graph(catalog, filters, genetic)? else {
        return Ok(());
    };
    let order = if genetic {
        graph.genetic()
    } else {
        graph.dynamic()
    };
    if let Some(order) = order {
        spine.apply(&order, &mut block.projection, filters);
    }
    Ok(())
}

impl Spine<'_, '_> {
    fn graph<C: PlanCatalog>(
        &self,
        catalog: &C,
        filters: &[Predicate],
        genetic: bool,
    ) -> Result<Option<Graph>, C::Error> {
        let n = self.tables.len();
        if filters.len() + self.joins.iter().map(|on| on.len()).sum::<usize>() > n * 4 {
            return Ok(None);
        }
        let mut graph = Graph {
            rows: Vec::with_capacity(n),
            edges: vec![vec![]; n],
        };
        for leaf in &self.tables {
            let (table, local) = scan_parts(leaf);
            let Some(rows) = catalog
                .analyzed_rows(table)?
                .filter(|n| n.is_finite() && *n >= 0.)
            else {
                return Ok(None);
            };
            let mut rows = f64::from(rows.max(1.));
            for test in local {
                let Some(fraction) = selectivity(catalog, table, test, rows)? else {
                    return Ok(None);
                };
                rows = (rows * fraction).max(1.);
            }
            graph.rows.push(rows);
        }
        for test in filters
            .iter()
            .chain(self.joins.iter().flat_map(|on| on.iter()))
        {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            } = test
            else {
                return Ok(None);
            };
            let (i, j) = (a.relation.0, b.relation.0);
            if i >= n || j >= n || i == j || !test.is_immutable() {
                return Ok(None);
            }
            let comparison = crate::access::key_comparison(*operator);
            if !genetic
                && (comparison != Some(Comparison::Eq)
                    || a.column_type.sql_type != b.column_type.sql_type
                    || !a.column_type.sql_type.is_signed_integer())
            {
                return Ok(None);
            }
            let selectivity = match comparison {
                Some(Comparison::Eq) => {
                    let (Some(x), Some(y)) = (a.catalog_id(), b.catalog_id()) else {
                        return Ok(None);
                    };
                    let distinct = |i: usize, id| -> Result<f64, C::Error> {
                        Ok(catalog
                            .estimated_groups(scan_parts(self.tables[i]).0, id)?
                            .map(f64::from)
                            .unwrap_or(graph.rows[i].min(200.))
                            .max(1.))
                    };
                    1. / distinct(i, x.0)?.max(distinct(j, y.0)?)
                }
                Some(Comparison::Ne) => 0.99,
                Some(Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge) => 1. / 3.,
                _ => return Ok(None),
            };
            graph.edges[i].push((j, selectivity));
            graph.edges[j].push((i, selectivity));
        }
        Ok(Some(graph))
    }

    fn apply(
        self,
        order: &[usize],
        columns: &mut [query::TargetEntry<'_>],
        filters: &mut [Predicate],
    ) {
        let Self {
            mut tables,
            mut joins,
        } = self;
        let n = tables.len();
        let mut positions = vec![0; n];
        for (i, &id) in order.iter().enumerate() {
            positions[id] = i;
        }
        let mut remap = |mut v: query::Var, _: usize| {
            v.relation.0 = positions[v.relation.0];
            Some(Expr::Column(ColumnRef::Column(v)))
        };
        for target in columns {
            target.expression.substitute_columns(&mut remap);
        }
        for test in filters {
            test.substitute_columns(&mut remap);
        }
        // Install each ON term on the first prefix containing both inputs.
        let mut moved = Vec::new();
        for conditions in &mut joins {
            moved.append(conditions);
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
            joins[a.relation.0.max(b.relation.0) - 1].push(test);
        }
        // Each leaf carries its own filters through the permutation.
        for node in &mut tables {
            let scan = match &mut **node {
                LogicalPlan::Filter { input, predicates } => {
                    for predicate in predicates {
                        predicate.substitute_columns(&mut remap);
                    }
                    input.as_mut()
                }
                scan => scan,
            };
            let LogicalPlan::Scan { relation, .. } = scan else {
                unreachable!()
            };
            relation.0 = positions[relation.0];
        }
        // Slots stay fixed. Move the authorized table references and aliases
        // by permutation cycles, without cloning a scan or an expression tree.
        for i in 0..n {
            while positions[i] != i {
                let j = positions[i];
                let (head, tail) = tables.split_at_mut(j);
                std::mem::swap(head[i], tail[0]);
                positions.swap(i, j);
            }
        }
    }
}

fn scan_parts<'a, 'sql>(
    leaf: &'a LogicalPlan<'sql>,
) -> (&'a query::RelationRef<'sql>, &'a [Predicate]) {
    let (scan, filters) = match leaf {
        LogicalPlan::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        node => (node, &[][..]),
    };
    let LogicalPlan::Scan { table, .. } = scan else {
        unreachable!()
    };
    (table, filters)
}

// Use a measured distinct count for equality. Inequalities without a
// compatible histogram use the same fallback as the two-input planner.
fn selectivity<C: PlanCatalog>(
    catalog: &C,
    table: &query::RelationRef<'_>,
    test: &Predicate,
    rows: f64,
) -> Result<Option<f64>, C::Error> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = test
    else {
        return Ok(None);
    };
    let (Expr::Column(ColumnRef::Column(var)), Expr::SignedInteger { value, .. }) = (left, right)
    else {
        return Ok(None);
    };
    let Some(column) = var.catalog_id() else {
        return Ok(None);
    };
    Ok(match crate::access::key_comparison(*operator) {
        Some(op @ (Comparison::Eq | Comparison::Ne)) => {
            let distinct = catalog
                .estimated_groups(table, column.0)?
                .map(f64::from)
                .unwrap_or(rows.min(200.))
                .max(1.);
            let eq = 1. / distinct;
            Some(if op == Comparison::Eq { eq } else { 1. - eq })
        }
        Some(Comparison::Lt | Comparison::Gt | Comparison::Le | Comparison::Ge) => {
            let fraction = match operator {
                query::ComparisonOperator::Catalog(proc) => match proc.operator {
                    Some(op) => catalog.scalar_selectivity(table, None, op, left, *value)?,
                    None => None,
                },
                _ => None,
            };
            Some(fraction.unwrap_or(1.0 / 3.0))
        }
        _ => None,
    })
}

fn plain_projection(columns: &[query::TargetEntry<'_>], n: usize) -> bool {
    columns.iter().all(|t| {
        matches!(&t.expression,
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 < n)
    })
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
