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

pub(super) fn build<'a, R: StatementReader>(
    storage: &inner::Prepared<R::Storage>,
    reader: &R,
    slots: [InputSlot; 2],
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    mut read: Option<&mut u64>,
) -> Result<Option<Index>, R::Error> {
    let mut rows = storage.scan(reader)?;
    let mut index = Index::new(memory);
    while let Some(row) = rows.advance()? {
        control.check()?;
        if let Some(count) = read.as_deref_mut() {
            *count += 1;
        }
        let get = |slot: InputSlot| {
            row.owned_value(slot.0, &sql_types::Oid::INT8.sql_type())
                .and_then(|value| value.as_i64())
                .map_err(physical_expr::Error::from)
        };
        if !index.insert(get(slots[0])?, get(slots[1])?) {
            return Ok(None);
        }
    }
    Ok(Some(index))
}

// A filtered pair probe can stop as soon as one visible match settles it.
// Keep the same snapshot cursor and indexed prefix across suspended pulls.
pub(super) struct Probe<E> {
    rows: Option<OwnedScan<E>>,
    started: bool,
    keys: [(InputSlot, InputSlot); 2],
    index: Index,
}

impl<E> Probe<E> {
    pub(super) fn new(
        rows: OwnedScan<E>,
        keys: [(InputSlot, InputSlot); 2],
        memory: &MemoryBudget,
    ) -> Self {
        Self {
            started: false,
            rows: Some(rows),
            keys,
            index: Index::new(memory),
        }
    }

    pub(super) fn accepts<T, I>(
        &mut self,
        node: &Operator<T, I>,
        left: impl Fn(InputSlot) -> Result<ScalarValue, Error>,
        any: bool,
        control: ExecContext<'_>,
        keep: impl Fn(&[ScalarValue]) -> Result<bool, Error>,
    ) -> Result<Option<bool>, E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        let integer = |row: &[ScalarValue], slot: InputSlot| {
            row.get(slot.0)
                .ok_or(Error::MissingInput)?
                .as_i64()
                .map_err(Error::from)
        };
        let [(a, x), (b, y)] = self.keys;
        let (a, b) = (
            left(a)?.as_i64().map_err(Error::from)?,
            left(b)?.as_i64().map_err(Error::from)?,
        );
        let before = self.index.len();
        let mut read = 0;
        let mut complete = true;
        if let Some(rows) = &mut self.rows {
            while self.index.accepts(a, b, any) != any {
                control.check()?;
                let Some(right) = rows.next().transpose()? else {
                    self.rows = None;
                    break;
                };
                read += 1;
                if keep(&right)? && !self.index.insert(integer(&right, x)?, integer(&right, y)?) {
                    complete = false;
                    break;
                }
            }
        }
        if let Some(metrics) = control.metrics {
            if !self.started || read > 0 {
                metrics.record_build_part(
                    node,
                    read,
                    complete.then(|| self.index.len() - before),
                    !self.started,
                );
                self.started = true;
            }
        }
        Ok(complete.then(|| self.index.accepts(a, b, any)))
    }
}
