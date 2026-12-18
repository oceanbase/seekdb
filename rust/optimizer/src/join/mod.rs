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

//! Bounded left-deep search for reorderable inner equijoins.

use crate::{
    access::Rank,
    cost::{ProbeCost, ProbeRows},
    path::{valid_cost, ProbeKind},
};

mod equality;
pub(crate) mod reorder;

pub struct JoinStats {
    pub primary: u64,
    pub rows: Option<f64>,
    /// Column ID and whether a single-column equality is unique.
    pub indexes: Vec<(u64, bool)>,
}

/// A strategy proposes a full permutation, or None to keep the input order.
pub type Search = fn(&[Input], &[Edge], ProbeCost) -> Option<Vec<usize>>;

pub(crate) const MAX: usize = 6;

#[derive(Clone, Copy)]
pub struct Input {
    pub rows: Option<f64>,
    pub point: bool,
}

/// Both can exist on one column and have different configured costs.
#[derive(Default, Clone, Copy)]
pub struct IndexKeys {
    pub ordinary: bool,
    pub unique: bool,
}

#[derive(Clone, Copy)]
pub struct Edge {
    pub left: usize,
    pub right: usize,
    pub left_primary: bool,
    pub right_primary: bool,
    pub left_index: IndexKeys,
    pub right_index: IndexKeys,
}

#[derive(Default, Clone, Copy)]
struct Links {
    any: usize,
    primary: usize,
    indexed: usize,
    unique: usize,
}

impl Input {
    pub(crate) fn scan_rows(self) -> Option<f64> {
        self.rows.map(|n| n.max(1.))
    }

    fn driver_rows(self) -> Option<f64> {
        if self.point {
            Some(1.)
        } else {
            self.scan_rows()
        }
    }

    pub(crate) fn probe_rows(self, outer: f64) -> Option<ProbeRows> {
        let inner = self.scan_rows()?;
        let output = if self.point { outer } else { outer.max(inner) };
        Some(ProbeRows { outer, inner, output })
    }
}

impl Links {
    /// A primary probe short-circuits in both search and final lowering.
    fn step(self, mask: usize, rows: ProbeRows, estimate: ProbeCost) -> (f64, f64) {
        if mask & self.primary != 0 {
            return (rows.outer, rows.outer);
        }
        let score = |kind| valid_cost(estimate(kind, Some(rows)));
        let mut best = score(ProbeKind::Lookup).min(score(ProbeKind::NestedLoop));
        if mask & self.indexed != 0 {
            best = best.min(score(ProbeKind::Index(Rank::Equality)));
        }
        if mask & self.unique != 0 {
            best = best.min(score(ProbeKind::Index(Rank::UniqueEquality)));
        }
        (best, rows.output)
    }
}

#[derive(Default, Clone, Copy)]
struct Path {
    cost: f64,
    rows: f64,
    last: usize,
}

/// Return logical input numbers in physical order, or None to retain SQL order.
pub fn order(inputs: &[Input], edges: &[Edge], estimate: ProbeCost) -> Option<Vec<usize>> {
    let n = inputs.len();
    if !(2..=MAX).contains(&n) {
        return None;
    }
    // Incomplete statistics cannot rank scans. Only promote a known point read.
    let driver = if inputs.iter().any(|t| t.rows.is_none()) {
        let first = inputs.iter().position(|t| t.point)?;
        if first == 0 {
            return None;
        }
        Some(first)
    } else {
        None
    };

    // Union all usable keys so predicate order cannot hide a primary probe.
    let mut links = [Links::default(); MAX];
    for e in edges {
        if e.left >= n || e.right >= n {
            return None;
        }
        for (inner, outer, primary, indexed) in [
            (e.left, e.right, e.left_primary, e.left_index),
            (e.right, e.left, e.right_primary, e.right_index),
        ] {
            links[inner].any |= 1 << outer;
            if primary {
                links[inner].primary |= 1 << outer;
            }
            if indexed.ordinary {
                links[inner].indexed |= 1 << outer;
            }
            if indexed.unique {
                links[inner].unique |= 1 << outer;
            }
        }
    }

    // Preserve binding order wherever connectivity permits.
    if let Some(first) = driver {
        let mut order = Vec::with_capacity(n);
        order.push(first);
        let mut mask = 1 << first;
        while order.len() < n {
            let i = (0..n).find(|&i| mask & (1 << i) == 0 && mask & links[i].any != 0)?;
            order.push(i);
            mask |= 1 << i;
        }
        return Some(order);
    }

    let mut best = [None; 1 << MAX];
    best[0] = Some(Path::default());
    let full = (1 << n) - 1;
    for mask in 0..full {
        let Some(prefix) = best[mask] else { continue };
        for (i, input) in inputs.iter().enumerate() {
            let keys = links[i];
            if mask & (1 << i) != 0 || (mask != 0 && mask & keys.any == 0) {
                continue;
            }
            let mut path = prefix;
            path.last = i;
            if mask == 0 {
                path.rows = input.driver_rows()?;
                path.cost = path.rows;
            } else {
                let (cost, rows) = keys.step(mask, input.probe_rows(prefix.rows)?, estimate);
                path.cost += cost;
                path.rows = rows;
            }
            // Ascending masks visit the original prefix first on equal costs.
            let slot = &mut best[mask | (1 << i)];
            if slot.is_none_or(|old| path.cost < old.cost) {
                *slot = Some(path);
            }
        }
    }
    let mut mask = full;
    let mut result = [0; MAX];
    let order = &mut result[..n];
    for id in order.iter_mut().rev() {
        *id = best[mask]?.last;
        mask ^= 1 << *id;
    }
    order.iter().copied().ne(0..n).then(|| order.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(inputs: &[Input], edges: &[Edge]) -> Option<Vec<usize>> {
        super::order(inputs, edges, crate::cost::probe)
    }

    fn table(rows: Option<f64>) -> Input {
        Input { rows, point: false }
    }

    fn edge(left: usize, right: usize) -> Edge {
        Edge {
            left,
            right,
            left_primary: false,
            right_primary: false,
            left_index: IndexKeys::default(),
            right_index: IndexKeys::default(),
        }
    }

    #[test]
    fn missing_rows_only_allow_a_point_driver() {
        let mut inputs = [table(Some(100_000.0)), table(None)];
        let keys = [edge(0, 1)];
        assert_eq!(order(&inputs, &keys), None);
        inputs[1].point = true;
        assert_eq!(order(&inputs, &keys), Some(vec![1, 0]));
        inputs.swap(0, 1);
        assert_eq!(order(&inputs, &keys), None);
    }

    #[test]
    fn start_from_a_point_and_follow_connected_edges() {
        let mut inputs = [table(None), table(None), table(None)];
        let mut edges = [edge(0, 1), edge(1, 2)];
        edges[0].left_primary = true;
        assert_eq!(order(&inputs, &edges), None);
        inputs[2].point = true;
        assert_eq!(order(&inputs, &edges), Some(vec![2, 1, 0]));
        assert_eq!(order(&inputs, &edges[..1]), None);
    }

    #[test]
    fn prefer_small_drivers_and_the_best_available_probe() {
        let inputs = [table(Some(100.0)), table(Some(100.0))];
        let mut key = edge(0, 1);
        assert_eq!(order(&inputs, &[edge(0, 1)]), None);
        key.left_index.ordinary = true;
        assert_eq!(order(&inputs, &[key]), Some(vec![1, 0]));
        let primary = Edge {
            right_primary: true,
            ..edge(0, 1)
        };
        assert_eq!(order(&inputs, &[key, primary]), None);
        assert_eq!(
            order(&[table(Some(100.0)), table(Some(2.0))], &[edge(0, 1)]),
            Some(vec![1, 0])
        );
    }

    #[test]
    fn limit_search_to_six_tables() {
        let mut inputs = [table(Some(100.0)); 7];
        inputs[5].point = true;
        let edges: Vec<_> = (0..6).map(|i| edge(i, i + 1)).collect();
        assert_eq!(order(&inputs[..6], &edges[..5]), Some(vec![5, 4, 3, 2, 1, 0]));
        assert_eq!(order(&inputs, &edges), None);
    }
}
