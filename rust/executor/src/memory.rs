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

use std::{cell::Cell, mem::size_of};

use row_data::Value;

pub(super) const DEFAULT_MEMORY_BUDGET_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimit;

impl From<MemoryLimit> for error::Error {
    fn from(_: MemoryLimit) -> Self {
        sql_error::Diagnostic::error(sql_error::SqlState::OUT_OF_MEMORY, "query memory limit exceeded").into()
    }
}

pub(super) struct MemoryBudget {
    limit: usize,
    used: Cell<usize>,
    pub(super) spill: Option<super::spill::SpillBudget>,
}

impl MemoryBudget {
    pub(super) fn new(limit: usize, spill: Option<u64>) -> Self {
        Self { limit, used: Cell::new(0), spill: spill.map(super::spill::SpillBudget::new) }
    }

    pub(super) fn reserve(&self) -> Reservation<'_> {
        Reservation { budget: self, bytes: 0 }
    }
}

pub(super) struct Reservation<'a> {
    budget: &'a MemoryBudget,
    bytes: usize,
}

impl Reservation<'_> {
    pub(super) fn grow(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        self.resize(self.bytes.checked_add(bytes).ok_or(MemoryLimit)?)
    }

    pub(super) fn resize(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        let other = self.budget.used.get() - self.bytes;
        let used = other.checked_add(bytes).filter(|used| *used <= self.budget.limit).ok_or(MemoryLimit)?;
        self.budget.used.set(used);
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn release(&mut self, bytes: usize) {
        self.bytes -= bytes;
        self.budget.used.set(self.budget.used.get() - bytes);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.release(self.bytes);
    }
}

pub(super) fn row_bytes(row: &Vec<Value>) -> usize {
    row.iter().fold(row.capacity().saturating_mul(size_of::<Value>()), |bytes, value| {
        bytes.saturating_add(payload_bytes(value))
    })
}

pub(super) fn payload_bytes(value: &Value) -> usize {
    match value {
        Value::Text(value, _) | Value::Binary(value) | Value::Json(value) | Value::Geometry(value) => value.len(),
        // SQL decimals have at most 65 digits. Charge space for the coefficient allocation.
        Value::Decimal(_) => size_of::<scalar::Decimal>() + 64,
        Value::EnumSetInner(value) => size_of::<row_data::EnumSetInner>() + value.label.len(),
        _ => 0,
    }
}
