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

//! Apply proven monotone bounds to a sorted window stream. Once the bound
//! fails, stop pulling an unpartitioned stream, or resume at a changed key.
use super::{row_bytes, window::Changes, Error, MemoryBudget, MemoryLimit, SortKey, Source};
use physical_plan::{WindowCondition, WindowConditions};

pub(super) fn accepts(
    source: Source<'_>,
    changes: &Changes,
    conditions: &[WindowCondition],
) -> Result<bool, Error> {
    for condition in conditions {
        let Some(value) = changes.read(source, condition.slot)?
            .as_i64()
            .map_err(Error::from)?
        else {
            return Ok(false);
        };
        let order = value.cmp(&condition.bound);
        if !condition.operator.test(if condition.bound_first {
            order.reverse()
        } else {
            order
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) struct Conditions {
    stopped: Option<Vec<values::ScalarValue>>,
    remaining: Option<usize>,
    memory: crate::Reservation,
    pub(super) removed: u64,
}

impl Conditions {
    pub(super) fn new(
        keys: &[SortKey],
        conditions: &WindowConditions,
        outputs: &[(super::InputSlot, physical_plan::WindowValue)],
        budget: &MemoryBudget,
    ) -> Self {
        // ROW_NUMBER has a known first failing row for either spelling of a
        // monotone bound. Include that row in the last pull and retain wide
        // batches before it. Other monotone functions can stop on any row.
        let remaining = if keys.is_empty() && !conditions.pass_through {
            conditions
                .stop
                .iter()
                .map(|condition| {
                    if outputs.iter().any(|(slot, value)| {
                        *slot == condition.slot
                            && matches!(value, physical_plan::WindowValue::RowNumber)
                    }) {
                        let inclusive = condition.operator.test(std::cmp::Ordering::Equal);
                        condition.bound.saturating_add(i64::from(inclusive)).max(1) as usize
                    } else {
                        1
                    }
                })
                .min()
        } else {
            None
        };

        Self {
            stopped: None,
            remaining,
            memory: budget.reserve(),
            removed: 0,
        }
    }

    pub(super) fn finished(&self, partition: &[SortKey]) -> bool {
        self.stopped.is_some() && partition.is_empty()
    }

    pub(super) fn keep<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        source: Source<'_>,
        changes: &Changes,
        keys: &[physical_plan::BoundSortKey<'_>],
        partition: &[SortKey],
        conditions: &WindowConditions,
    ) -> Result<bool, E> {
        if conditions.pass_through {
            return Ok(true);
        }
        if let Some(left) = &mut self.remaining {
            *left = left.saturating_sub(1).max(1);
        }
        if let Some(key) = &self.stopped {
            if source.same_group(key, keys)? {
                return Ok(false);
            }
            self.stopped = None;
            self.memory.resize(0)?;
        }
        if !accepts(source, changes, &conditions.stop)? {
            let key = source.retain_keys(partition)?;
            self.memory.resize(row_bytes(&key))?;
            self.stopped = Some(key);
            return Ok(false);
        }
        if !accepts(source, changes, &conditions.recheck)? {
            self.removed += 1;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn demand(&self, max: std::num::NonZeroUsize) -> std::num::NonZeroUsize {
        self.remaining
            .and_then(std::num::NonZeroUsize::new)
            .map_or(max, |n| n.min(max))
    }
}
