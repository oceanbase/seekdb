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

use std::cmp::Reverse;
use std::collections::BinaryHeap;

const EF: usize = 64;
pub fn search(
    mut current: u32,
    mut best: u32,
    levels: u32,
    mut expand: impl FnMut(u32, u32) -> Vec<(u32, u32)>,
) -> Vec<u32> {
    for layer in (1..levels).rev() {
        loop {
            let previous = current;
            for (other, dist) in expand(previous, layer) {
                if dist < best {
                    best = dist;
                    current = other;
                }
            }
            if previous == current {
                break;
            }
        }
    }
    let mut frontier = BinaryHeap::from([Reverse((best, current))]);
    let mut hits = BinaryHeap::from([(best, current)]);
    while let Some(Reverse((dist, id))) = frontier.pop() {
        if hits.len() == EF && dist > hits.peek().unwrap().0 {
            break;
        }
        for (next, d) in expand(id, 0) {
            if hits.len() < EF || d < hits.peek().unwrap().0 {
                frontier.push(Reverse((d, next)));
                hits.push((d, next));
                if hits.len() > EF {
                    hits.pop();
                }
            }
        }
    }
    hits.into_sorted_vec()
        .iter()
        .take(10)
        .map(|p| p.1)
        .collect()
}
