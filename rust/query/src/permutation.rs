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

//! Order parallel arrays of SQL keys, rows and expressions by position.

use std::cmp::Ordering;

/// Map output positions to input slots. Equal keys keep their input order.
/// Only indices move during comparison, even for large expression trees.
pub fn stable_order(count: usize, compare: &mut dyn FnMut(usize, usize) -> Ordering) -> Vec<usize> {
    let mut order: Vec<_> = (0..count).collect();
    order.sort_by(|&a, &b| compare(a, b));
    order
}

/// Apply an output-to-input permutation to one or more aligned arrays.
/// Each swap places one slot in its final position. Mark visited positions
/// in the permutation itself so no visited bitmap or row copy is needed.
pub fn apply(mut order: Vec<usize>, mut swap: impl FnMut(usize, usize)) {
    for start in 0..order.len() {
        let mut current = start;
        while order[current] != start {
            let next = std::mem::replace(&mut order[current], current);
            assert!(next != current, "duplicate input position");
            swap(current, next);
            current = next;
        }
        order[current] = current;
    }
}
