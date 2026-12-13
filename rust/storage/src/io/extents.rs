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

//! Address-ordered, disjoint half-open ranges in 4 KiB pages.
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct FreeSpace {
    pub ranges: BTreeMap<usize, usize>,
    pub pages: usize,
}

impl FreeSpace {
    pub fn first(&self, pages: usize) -> Option<usize> {
        self.ranges
            .iter()
            .find_map(|(&start, &end)| (end - start >= pages).then_some(start))
    }

    pub fn tail(&self, limit: usize) -> usize {
        self.ranges
            .last_key_value()
            .filter(|&(_, &end)| end == limit)
            .map_or(limit, |(&start, _)| start)
    }

    pub fn take(&mut self, start: usize, pages: usize) -> bool {
        let Some((&left, &right)) = self.ranges.range(..=start).next_back() else {
            return false;
        };
        if pages > right.saturating_sub(start) {
            return false;
        }
        let end = start + pages;
        self.ranges.remove(&left);
        if left < start {
            self.ranges.insert(left, start);
        }
        if end < right {
            self.ranges.insert(end, right);
        }
        self.pages -= pages;
        true
    }

    pub fn release(&mut self, start: usize, end: usize) {
        self.pages += end - start;
        let mut left = start;
        if let Some((&prev, &limit)) = self.ranges.range(..start).next_back() {
            debug_assert!(limit <= start);
            if limit == start {
                left = prev;
                self.ranges.remove(&prev);
            }
        }
        let right = self.ranges.remove(&end).unwrap_or(end);
        assert!(self.ranges.insert(left, right).is_none());
    }
}
