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

//! A lateral scan may replay only a complete, successfully read result.
//! The cache and its memory charges are local to a nested-loop invocation.
use super::*;
use crate::{memory::Reservation, plan::InnerReuse};
use std::{collections::HashMap, rc::Rc};

type Batch<'m> = (Vec<Vec<ScalarValue>>, Reservation<'m>);

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Null,
    Integer(i64),
    // Retain the stored representation too. Replaying a projected value
    // must preserve its physical size and compression metadata.
    Text(std::sync::Arc<[u8]>, Option<usize>, bool),
}

impl Key {
    fn read(value: &ScalarValue) -> Result<Self, Error> {
        if value.is_null() {
            Ok(Self::Null)
        } else if let Ok(Some(n)) = value.as_i64() {
            Ok(Self::Integer(n))
        } else {
            Ok(Self::Text(value.clone().into_bytes()?, value.stored_size(), value.is_pglz()))
        }
    }

    fn payload(&self) -> usize {
        match self {
            Self::Text(bytes, ..) => bytes.len() + 2 * std::mem::size_of::<usize>(),
            _ => 0,
        }
    }
}

pub(super) struct Cache<'m> {
    strategy: InnerReuse,
    entries: HashMap<[Key; 2], Rc<Batch<'m>>>,
    remaining: usize,
}

impl<'m> Cache<'m> {
    pub(super) fn new(strategy: InnerReuse, memory: &MemoryBudget) -> Self {
        Self {
            strategy,
            entries: HashMap::new(),
            remaining: memory
                .sort_target
                .unwrap_or(crate::memory::DEFAULT_MEMORY_BUDGET_BYTES / 16),
        }
    }

    pub(super) fn rows<E: From<Error>>(
        &mut self,
        outer: &[ScalarValue],
        mut stats: Option<&mut crate::CacheStats>,
        run: impl FnOnce() -> Result<Batch<'m>, E>,
    ) -> Result<Rows<'m>, E> {
        let read = |slot: scalar::InputSlot| Key::read(outer.get(slot.0).ok_or(Error::MissingInput)?);
        let key = match self.strategy {
            InnerReuse::Memoize { slot, .. } => {
                // Lookup results depend on equality of the search values.
                // Only projected lateral parameters need the original storage metadata.
                let logical = match read(slot)? {
                    Key::Text(bytes, ..) => Key::Text(bytes, None, false),
                    key => key,
                };
                [logical, Key::Null]
            }
            InnerReuse::MemoizeBinary { first, second } => [
                read(first)?, second.map(read).transpose()?.unwrap_or(Key::Null)
            ],
            InnerReuse::MemoizePair { slots: [a, b] } => [read(a)?, read(b)?],
            _ => return run().map(Rows::consume),
        };
        if let Some(batch) = self.entries.get(&key) {
            if let Some(stats) = stats { stats.hits += 1; }
            return Ok(Rows::Shared(batch.clone(), 0));
        }
        if let Some(stats) = &mut stats { stats.misses += 1; }
        let (values, mut reservation) = run()?;
        // A large result or a full cache can always fall back to a scan.
        let overhead = std::mem::size_of::<Batch>()
            + std::mem::size_of_val(&key)
            + key[0].payload() + key[1].payload()
            + 3 * std::mem::size_of::<usize>();
        let bytes = values
            .iter()
            .fold(overhead, |n, row| n.saturating_add(row_bytes(row)));
        if bytes > self.remaining || reservation.grow(overhead).is_err() {
            if let Some(stats) = stats { stats.overflows += 1; }
            return Ok(Rows::consume((values, reservation)));
        }
        self.remaining -= bytes;
        let batch = Rc::new((values, reservation));
        self.entries.insert(key, batch.clone());
        Ok(Rows::Shared(batch, 0))
    }
}

pub(super) enum Rows<'m> {
    Owned(std::vec::IntoIter<Vec<ScalarValue>>, Reservation<'m>),
    Shared(Rc<Batch<'m>>, usize),
}

impl<'m> Rows<'m> {
    fn consume((values, reservation): Batch<'m>) -> Self {
        Self::Owned(values.into_iter(), reservation)
    }

    pub(super) fn next(&mut self) -> Option<Vec<ScalarValue>> {
        match self {
            Self::Owned(values, _hold) => values.next(),
            Self::Shared(batch, index) => {
                let row = batch.0.get(*index)?;
                *index += 1;
                Some(row.clone())
            }
        }
    }
}
