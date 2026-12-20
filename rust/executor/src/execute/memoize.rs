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

pub(super) struct Cache<'m> {
    strategy: InnerReuse,
    entries: HashMap<[Option<i64>; 2], Rc<Batch<'m>>>,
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
        run: impl FnOnce() -> Result<Batch<'m>, E>,
    ) -> Result<Rows<'m>, E> {
        let read = |slot: scalar::InputSlot| outer.get(slot.0).ok_or(Error::MissingInput)?
            .as_i64().map_err(Error::from);
        let key = match self.strategy {
            InnerReuse::Memoize { slot, .. } => [read(slot)?, None],
            InnerReuse::MemoizePair { slots: [a, b] } => [read(a)?, read(b)?],
            _ => return run().map(Rows::consume),
        };
        if let Some(batch) = self.entries.get(&key) {
            return Ok(Rows::Shared(batch.clone(), 0));
        }
        let (values, mut reservation) = run()?;
        // A large result or a full cache can always fall back to a scan.
        let overhead = std::mem::size_of::<Batch>()
            + std::mem::size_of_val(&key)
            + 3 * std::mem::size_of::<usize>();
        let bytes = values
            .iter()
            .fold(overhead, |n, row| n.saturating_add(row_bytes(row)));
        if bytes > self.remaining || reservation.grow(overhead).is_err() {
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
