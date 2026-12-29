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
mod bounded;
pub mod window;
pub(crate) mod preserve;
pub use preserve::{MergeKeys,Field};
pub(crate) mod nested;
pub(crate) mod singleton;
pub use singleton::Singleton;
pub(crate) mod restriction;
pub use restriction::reads_prefix;
pub use nested::{JoinPlan, Probe, smaller_left};
pub use preserve::Unmatched;
pub mod hash;
pub mod equality;
pub mod extension;
pub mod inputs;
pub mod catalog;
pub mod fractional;
pub(crate) mod parameterized;
pub use parameterized::Parameterized;
pub use bounded::{JoinStrategy,Side,Rescan};
pub(crate) use bounded::select;
mod pair;
pub mod placement;
pub mod point;
pub mod sequence;
pub mod projection;
mod memoize;
pub use memoize::{Cache, CacheKey};

use super::Statistics;
use crate::path::{Cost, Estimate, Inputs, Path, Paths, Properties, Request, ResultId};
use crate::logical_plan::join::Spine;
use crate::{JoinScope, LogicalOperator};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate};

#[derive(Clone, Copy)]
pub struct Search {
    pub collapse_limit: usize,
    pub geqo_threshold: Option<usize>,
}

const DP_LIMIT: usize = 6;

struct Graph {
    rows: Vec<f64>,
    // A comparison becomes available as soon as both endpoints are joined.
    edges: Vec<Vec<(usize, f64)>>,
}

impl Graph {
    fn extend(&self, path: Estimate, seen: u64, i: usize) -> Estimate {
        let n = self.rows[i];
        if seen == 0 {
            return Estimate {
                cost: 0.,
                rows: n,
            };
        }
        let mut rows = path.rows * n;
        for &(j, selectivity) in &self.edges[i] {
            if seen & (1 << j) != 0 {
                rows *= selectivity;
            }
        }
        let rows = rows.max(1.);
        Estimate {
            // Read both sides, build the hash table and emit each match.
            cost: path.cost + path.rows + 2. * n + rows,
            rows,
        }
    }

    fn cost(&self, order: &[usize]) -> f64 {
        let mut path = Estimate::default();
        let mut seen = 0;
        for &i in order {
            path = self.extend(path, seen, i);
            seen |= 1 << i;
        }
        path.cost
    }

    /// Each subset denotes one logical result in this join region. Keep
    /// both the prefix and the base input by ID. A cheaper prefix found
    /// later cannot change the meaning of an already costed parent.
    fn dynamic(&self) -> Option<Vec<usize>> {
        enum Step { Scan(usize), Extend }
        let n = self.rows.len();
        let full = (1usize << n) - 1;
        let mut paths = Paths::new(full);
        let mut best = vec![None; full + 1];
        for (i, &rows) in self.rows.iter().enumerate() {
            let mask = 1 << i;
            best[mask] = Some(paths.add(Path {
                result: ResultId(mask), strategy: Step::Scan(i), inputs: Inputs::None,
                properties: Properties::default(),
                cost: Cost::Estimated { startup: 0., total: Estimate { cost: 0., rows } },
            }));
        }
        for mask in 1..full {
            let Some(prefix) = best[mask] else { continue };
            let estimate = paths.get(prefix).cost.estimate()?;
            for i in 0..n {
                let bit = 1 << i;
                if mask & bit != 0 || !self.edges[i].iter().any(|&(j, _)| mask & (1 << j) != 0) {
                    continue;
                }
                let next = mask | bit;
                let total = self.extend(estimate, mask as u64, i);
                if !total.cost.is_finite() { continue; }
                let request = Request::serial(ResultId(next));
                let candidate = paths.add(Path {
                    result: request.result, strategy: Step::Extend,
                    inputs: Inputs::Pair(prefix, best[bit]?),
                    properties: Properties::default(),
                    cost: Cost::Estimated { startup: 0., total },
                });
                best[next] = paths.choose(&request, best[next].into_iter().chain([candidate]));
            }
        }
        let original: Vec<_> = (0..n).collect();
        let mut current = best[full]?;
        if paths.get(current).cost.estimate()?.cost >= self.cost(&original) { return None; }
        let mut order = Vec::with_capacity(n);
        loop {
            let path = paths.get(current);
            match path.strategy {
                Step::Scan(relation) => { order.push(relation); break; }
                Step::Extend => {
                    let Step::Scan(relation) = paths.get(path.inputs.get(1)?).strategy else { return None };
                    order.push(relation);
                    current = path.inputs.get(0)?;
                }
            }
        }
        order.reverse();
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
pub(crate) fn reorder<C: Statistics>(catalog: &C, node: &mut LogicalOperator<'_>) -> Result<(), C::Error> {
    let LogicalOperator::Project { input, columns, join_scope, .. } = node else {
        return Ok(());
    };
    let n = match join_scope {
        JoinScope::Fixed | JoinScope::Ordered(_) => return Ok(()),
        JoinScope::Comma(n) | JoinScope::Explicit(n) => *n,
    };
    let Some(search) = catalog.join_search() else {
        return Ok(());
    };
    if !(2..=64).contains(&n) || !plain_projection(columns, n) {
        return Ok(());
    }
    let mut empty = Vec::new();
    let (node, filters) = match input.as_mut() {
        LogicalOperator::Filter { input, predicates } => (input.as_mut(), predicates),
        input => (input, &mut empty),
    };
    if *join_scope == JoinScope::Comma(2) && search.collapse_limit >= 2 && !filters.is_empty()
    {
        if let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Inner,
            lock: None,
            conditions,
            on_probes, ..
        } = node
        {
            if conditions.is_empty() && on_probes.is_empty() {
                if pair::reorder(catalog, left, right, columns, filters)? {
                    *join_scope = JoinScope::Ordered(Box::new([query::RelationIndex(1), query::RelationIndex(0)]));
                    return Ok(());
                }
            }
        }
    }
    let genetic = search.geqo_threshold.is_some_and(|min| min <= n);
    // GEQO may search a comma list even when explicit joins cannot be flattened.
    if (!genetic && !(3..=DP_LIMIT).contains(&n))
        || (n > search.collapse_limit
            && (!genetic || matches!(join_scope, JoinScope::Explicit(_))))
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
        spine.apply(&order);
        *join_scope = JoinScope::Ordered(order.into_iter().map(query::RelationIndex).collect());
    }
    Ok(())
}

impl Spine<'_, '_> {
    fn graph<C: Statistics>(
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
                        let (table, local) = scan_parts(self.tables[i]);
                        // Equality propagation must not discount this edge twice.
                        if local.iter().any(|p| crate::logical_optimizer::fixed_column(p) == Some(id)) {
                            return Ok(1.);
                        }
                        Ok(catalog
                            .estimated_groups(table, id)?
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

    fn apply(self, order: &[usize]) {
        let Self {
            mut tables,
            mut joins,
        } = self;
        let n = tables.len();
        let mut positions = vec![0; n];
        for (i, &id) in order.iter().enumerate() {
            positions[id] = i;
        }
        // Install each ON term on the first prefix containing both inputs.
        let mut moved = Vec::new();
        for conditions in &mut joins {
            moved.append(conditions);
        }
        for test in moved {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                ..
            } = &test
            else {
                unreachable!()
            };
            joins[positions[a.relation.0].max(positions[b.relation.0]) - 1].push(test);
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
    leaf: &'a LogicalOperator<'sql>,
) -> (&'a query::RelationRef<'sql>, &'a [Predicate]) {
    let (scan, filters) = match leaf {
        LogicalOperator::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        node => (node, &[][..]),
    };
    let LogicalOperator::Scan { table, .. } = scan else {
        unreachable!()
    };
    (table, filters)
}

// Use a measured distinct count for equality. Inequalities without a
// compatible histogram use the same fallback as the two-input planner.
fn selectivity<C: Statistics>(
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
