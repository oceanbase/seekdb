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

/// Stable counting order for a small, fixed number of groups. The rank
/// must be in 0..N and depend only on the original item at that position.
/// Already grouped input needs neither a permutation nor a second pass.
pub fn grouped_order<const N: usize>(count: usize, rank: impl Fn(usize) -> usize) -> Option<Vec<usize>> {
    let mut offsets = [0usize; N];
    let mut previous = 0;
    let mut sorted = true;
    for i in 0..count {
        let group = rank(i);
        sorted &= previous <= group;
        previous = group;
        offsets[group] += 1;
    }
    if sorted {
        return None;
    }
    let mut start = 0;
    for offset in &mut offsets {
        let size = *offset;
        *offset = start;
        start += size;
    }
    let mut order = vec![0; count];
    for i in 0..count {
        let next = &mut offsets[rank(i)];
        order[*next] = i;
        *next += 1;
    }
    Some(order)
}

pub fn group_by<const N: usize, T>(items: &mut [T], rank: impl Fn(&T) -> usize) {
    if let Some(order) = grouped_order::<N>(items.len(), |i| rank(&items[i])) {
        apply(order, |a, b| items.swap(a, b));
    }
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
