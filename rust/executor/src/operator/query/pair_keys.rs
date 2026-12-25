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

//! A row comparison can be false despite one unknown field. For a
//! partially null probe, index the projections that can still disprove
//! equality. Only IN and NOT IN used as filters may discard UNKNOWN.
use super::*;
use crate::operator::memory::Reservation;
use physical_expr::InputSlot;
use std::collections::HashSet;

type Key = Option<i64>;

pub(super) struct Index {
    pairs: HashSet<(Key, Key)>,
    first: HashSet<Key>,
    second: HashSet<Key>,
    budget: Reservation,
}

impl Index {
    fn new(memory: &MemoryBudget) -> Self {
        Self {
            pairs: HashSet::new(),
            first: HashSet::new(),
            second: HashSet::new(),
            budget: memory.reserve(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.pairs.len()
    }

    pub(super) fn accepts(&self, x: Key, y: Key, any: bool) -> bool {
        if any {
            return x.is_some() && y.is_some() && self.pairs.contains(&(x, y));
        }
        let compatible = match (x, y) {
            (None, None) => !self.pairs.is_empty(),
            (None, _) => self.second.contains(&y) || self.second.contains(&None),
            (_, None) => self.first.contains(&x) || self.first.contains(&None),
            _ => [(x, y), (x, None), (None, y), (None, None)]
                .iter()
                .any(|p| self.pairs.contains(p)),
        };
        !compatible
    }

    fn insert(&mut self, x: Key, y: Key) -> bool {
        if self.pairs.contains(&(x, y)) {
            return true;
        }
        if self.pairs.len() == self.pairs.capacity() {
            let target = self.pairs.len().saturating_mul(2).max(16);
            // Allow for the bucket controls, load factor and power-of-two
            // rounding of all three hash tables, including both projections.
            if self.budget.resize(target.saturating_mul(192)).is_err()
                || self.pairs.try_reserve(target - self.pairs.len()).is_err()
                || self.first.try_reserve(target - self.first.len()).is_err()
                || self.second.try_reserve(target - self.second.len()).is_err()
            {
                return false;
            }
        }
        self.pairs.insert((x, y));
        self.first.insert(x);
        self.second.insert(y);
        true
    }
}

/// A filtered probe may be decided by the first row. Keep both the
/// prefix and the cursor so later probes can resume, without rescanning.
pub(super) struct Probe<C> {
    rows: Option<C>,
    slots: [InputSlot; 2],
    index: Index,
}

impl<C: Cursor> Probe<C>
where
    C::Error: From<Error> + From<ReadInterruption>,
{
    pub(super) fn new(rows: C, slots: [InputSlot; 2], memory: &MemoryBudget) -> Self {
        Self { rows: Some(rows), slots, index: Index::new(memory) }
    }

    pub(super) fn len(&self) -> usize {
        self.index.len()
    }

    /// None discards the partial index and retries this probe on the scan path.
    pub(super) fn accepts(
        &mut self,
        [x, y]: [Key; 2],
        any: bool,
        filtered: bool,
        control: ExecContext<'_>,
        mut read: Option<&mut u64>,
        keep: impl Fn(&dyn RowAccess) -> Result<bool, Error>,
    ) -> Result<Option<bool>, C::Error> {
        if let Some(mut rows) = self.rows.take() {
            // A match proves IN, and a compatible (possibly NULL) row
            // disproves acceptance by NOT IN. Only the converse needs EOF.
            while !filtered || self.index.accepts(x, y, any) != any {
                let Some(row) = rows.advance()? else {
                    return Ok(Some(self.index.accepts(x, y, any)));
                };
                control.check()?;
                if let Some(count) = read.as_deref_mut() { *count += 1; }
                if !keep(&row)? {
                    continue;
                }
                let get = |slot: InputSlot| {
                    row.value(slot.0, &sql_types::Oid::INT8.sql_type())
                        .and_then(|value| value.as_i64())
                        .map_err(physical_expr::Error::from)
                };
                if !self.index.insert(get(self.slots[0])?, get(self.slots[1])?) {
                    return Ok(None);
                }
            }
            self.rows = Some(rows);
        }
        Ok(Some(self.index.accepts(x, y, any)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_filters_agree_with_sql_row_comparisons() {
        let budget = MemoryBudget::new(8192, None);
        let values = [None, Some(-1), Some(2)];
        let domain: Vec<_> = values
            .iter()
            .flat_map(|&x| values.iter().map(move |&y| (x, y)))
            .collect();
        for mask in 0..1usize << domain.len() {
            let mut index = Index::new(&budget);
            let mut rows = Vec::new();
            for (i, &(x, y)) in domain.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    assert!(index.insert(x, y));
                    rows.push((x, y));
                }
            }
            for &(x, y) in &domain {
                let matches = rows.iter().any(|&(a, b)| {
                    x.zip(a).is_some_and(|(v, w)| v == w) && y.zip(b).is_some_and(|(v, w)| v == w)
                });
                let excludes = rows.iter().all(|&(a, b)| {
                    x.zip(a).is_some_and(|(v, w)| v != w) || y.zip(b).is_some_and(|(v, w)| v != w)
                });
                assert_eq!(index.accepts(x, y, true), matches);
                assert_eq!(index.accepts(x, y, false), excludes);
            }
        }
    }

    #[test]
    fn pair_filters_decline_a_partial_index_when_memory_runs_out() {
        let budget = MemoryBudget::new(8192, None);
        let mut index = Index::new(&budget);
        assert!(index.insert(Some(0), None));
        assert!((1..1000).any(|i| !index.insert(Some(i), Some(i))));
    }
}
