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

//! Execution-local temporary values. A program has at most one live range
//! of result slots. Reentrant SQL borrows another empty buffer, with no
//! outstanding RefCell borrow across a callback.

use crate::{Error, EvalContext, ScalarValue};
use sql_function::ExecutionControl;
use std::cell::{Cell, OnceCell, RefCell};

#[derive(Default)]
pub struct ExpressionState {
    pub(super) array_membership: sql_function::array::ArrayMembership,
    pub(super) scratch: Scratch,
    // Prepared expressions and row projections borrow the same empty buffer.
    // Only the current evaluation owns its initialized results.
    memo: RefCell<Vec<OnceCell<ScalarValue>>>,
    live_bytes: Cell<usize>,
}

#[derive(Default)]
pub(super) struct Scratch {
    values: RefCell<Vec<ScalarValue>>,
    capacity_hint: usize,
}

impl Scratch {
    pub(super) fn new(capacity_hint: usize) -> Self {
        Self {
            capacity_hint,
            ..Self::default()
        }
    }

    pub(super) fn run(
        &self,
        width: usize,
        context: &EvalContext<'_>,
        run: impl FnOnce(&mut [ScalarValue]) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error> {
        let mut slots = Slots::acquire(width, self.capacity_hint, &self.values, context, || {
            ScalarValue::NULL
        })?;
        run(slots.as_mut_slice())
    }
}

// Recall skips a subtree once it has published a result. SQL NULL is a
// result too, so only a branch we have not visited leaves its cell empty.
pub(super) type ProjectionMemo<'a> = Slots<'a, OnceCell<ScalarValue>>;

impl<'a> ProjectionMemo<'a> {
    #[inline]
    pub(super) fn open(count: usize, context: &EvalContext<'a>) -> Result<Option<Self>, Error> {
        if count == 0 {
            return Ok(None);
        }
        Self::acquire(count, count, &context.state.memo, context, OnceCell::new).map(Some)
    }

    #[inline]
    pub(super) fn cells(&self) -> &[OnceCell<ScalarValue>] {
        match &self.storage {
            Storage::One(value) => std::slice::from_ref(value),
            Storage::Buffer { values, .. } => values,
        }
    }
}

/// A row can hold a single shared result directly. Larger programs take
/// an empty buffer from the execution, never another row's live values.
/// Both layouts charge the same budget for the lifetime of the slots.
pub(super) struct Slots<'a, T> {
    storage: Storage<'a, T>,
    live: &'a Cell<usize>,
}

enum Storage<'a, T> {
    One(T),
    Buffer {
        values: Vec<T>,
        pool: &'a RefCell<Vec<T>>,
    },
}

impl<'a, T> Slots<'a, T> {
    #[inline]
    fn acquire(
        width: usize,
        hint: usize,
        pool: &'a RefCell<Vec<T>>,
        context: &EvalContext<'a>,
        initial: impl Fn() -> T,
    ) -> Result<Self, Error> {
        let live = &context.state.live_bytes;
        let available = context
            .control
            .memory_budget_bytes()
            .saturating_sub(live.get())
            / size_of::<T>();
        if width > available {
            return Err(Error::SpillMemory);
        }
        let storage = if width == 1 {
            Storage::One(initial())
        } else {
            // A narrower program must work even if another program cannot fit.
            let mut values = pool.take();
            let reserve = if hint <= available {
                width.max(hint)
            } else {
                width
            };
            values
                .try_reserve_exact(reserve)
                .map_err(|_| Error::SpillMemory)?;
            values.resize_with(width, initial);
            Storage::Buffer { values, pool }
        };
        live.set(live.get() + width * size_of::<T>());
        Ok(Self { storage, live })
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        match &mut self.storage {
            Storage::One(value) => std::slice::from_mut(value),
            Storage::Buffer { values, .. } => values,
        }
    }
}

impl<T> Drop for Slots<'_, T> {
    fn drop(&mut self) {
        let bytes = size_of_val(self.as_mut_slice());
        self.live.set(self.live.get() - bytes);
        if let Storage::Buffer { values, pool } = &mut self.storage {
            values.clear();
            pool.replace(std::mem::take(values));
        }
    }
}
