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

//! Compare alternatives for the same required output without storing the losers.

pub(super) fn valid_cost(cost: f64) -> f64 {
    if cost.is_finite() && cost >= 0.0 {
        cost
    } else {
        f64::INFINITY
    }
}

type Score<R> = (f64, R, u64);

pub(super) struct Best<T, R> {
    winner: Option<(Score<R>, T)>,
}

impl<T, R: Ord> Best<T, R> {
    pub fn new() -> Self {
        Self { winner: None }
    }

    /// Use zero for a rank-only search. Penalize invalid estimates consistently
    /// so that comparison never depends on the catalog iteration order.
    pub fn offer(&mut self, cost: f64, rank: R, id: u64, plan: T) {
        let cost = valid_cost(cost);
        let score = (cost, rank, id);
        if self.winner.as_ref().is_none_or(|(best, _)| score < *best) {
            self.winner = Some((score, plan));
        }
    }

    pub fn finish(self) -> Option<T> {
        self.winner.map(|(_, plan)| plan)
    }
}

#[test]
fn cost_then_rank_then_id_regardless_of_visit_order() {
    let paths = [
        (1.0, 2, 9),
        (2.0, 0, 1),
        (1.0, 1, 8),
        (1.0, 1, 6),
        (f64::NAN, 0, 0),
    ];
    for start in 0..paths.len() {
        let mut best = Best::new();
        for &(cost, rank, id) in paths.iter().cycle().skip(start).take(paths.len()) {
            best.offer(cost, rank, id, id);
        }
        assert_eq!(best.finish(), Some(6));
    }
}
