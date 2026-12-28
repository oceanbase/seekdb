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

//! Candidates are local to one search. A leaf or a pair with fixed inputs
//! compares paths directly. Left-deep join search also stores the exact
//! prefix of each candidate in an arena until extraction.

#[derive(Clone, Copy, Default)]
pub(crate) struct Estimate {
    pub cost: f64,
    pub rows: f64,
}

#[derive(Clone, Copy)]
struct PathId(usize);

pub(crate) struct Path<S> {
    pub strategy: S,
    pub estimate: Estimate,
}

impl<S> Path<S> {
    /// A tie retains the existing alternative and hence the written order.
    pub fn cheaper(self, candidate: Self) -> Self {
        if candidate.estimate.improves(self.estimate.cost) {
            candidate
        } else {
            self
        }
    }
}

impl Estimate {
    fn improves(&self, cost: f64) -> bool {
        self.cost.is_finite() && self.cost < cost
    }
}

struct JoinStep {
    prefix: Option<PathId>,
    relation: usize,
}

pub(crate) struct Paths {
    entries: Vec<Path<JoinStep>>,
    best: Vec<Option<PathId>>,
}

impl Paths {
    pub fn new(full: usize) -> Self {
        Self {
            entries: Vec::with_capacity(full),
            best: vec![None; full + 1],
        }
    }

    pub fn best(&self, subset: usize) -> Option<Estimate> {
        if subset == 0 {
            return Some(Estimate::default());
        }
        Some(self.entries[self.best[subset]?.0].estimate)
    }

    /// Only alternatives producing the same subset in the same scope
    /// compete here. A parent keeps its exact input even when that subset
    /// later acquires a cheaper alternative.
    pub fn consider(&mut self, subset: usize, relation: usize, estimate: Estimate) {
        let next = subset | (1 << relation);
        let current = self.best(next).map_or(f64::INFINITY, |old| old.cost);
        if !estimate.improves(current) {
            return;
        }
        let prefix = self.best[subset];
        debug_assert!(subset == 0 || prefix.is_some());
        self.best[next] = Some(PathId(self.entries.len()));
        self.entries.push(Path {
            strategy: JoinStep { prefix, relation },
            estimate,
        });
    }

    pub fn extract_if_cheaper(self, full: usize, original: f64) -> Option<Vec<usize>> {
        let mut current = self.best[full]?;
        if !self.entries[current.0].estimate.improves(original) {
            return None;
        }
        let mut order = Vec::with_capacity(full.count_ones() as usize);
        loop {
            let path = &self.entries[current.0].strategy;
            order.push(path.relation);
            let Some(prefix) = path.prefix else { break };
            current = prefix;
        }
        order.reverse();
        Some(order)
    }
}
