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
use super::{
    group_keys, row_bytes, same_group, Error, MemoryBudget, MemoryLimit, Pull, RowLayout, SortKey,
};
use physical_plan::{WindowCondition, WindowConditions};

pub(super) fn accepts(
    row: &[values::ScalarValue],
    conditions: &[WindowCondition],
) -> Result<bool, Error> {
    for condition in conditions {
        let Some(value) = row
            .get(condition.slot.0)
            .ok_or(Error::MissingInput)?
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
        let remaining = if keys.is_empty() {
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
        row: &[values::ScalarValue],
        keys: &[physical_plan::BoundSortKey<'_>],
        partition: &[SortKey],
        conditions: &WindowConditions,
    ) -> Result<bool, E> {
        if conditions.pass_through {
            return Ok(true);
        }
        if let Some(key) = &self.stopped {
            if same_group(key, row, keys)? {
                return Ok(false);
            }
            self.stopped = None;
            self.memory.resize(0)?;
        }
        if !accepts(row, &conditions.stop)? {
            let key = group_keys(row, partition)?;
            self.memory.resize(row_bytes(&key))?;
            self.stopped = Some(key);
            return Ok(false);
        }
        if !accepts(row, &conditions.recheck)? {
            self.removed += 1;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn demand(
        &self,
        max: std::num::NonZeroUsize,
    ) -> std::num::NonZeroUsize {
        self.remaining
            .and_then(std::num::NonZeroUsize::new)
            .map_or(max, |n| n.min(max))
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        partition: &[SortKey],
        layout: &RowLayout,
        conditions: &WindowConditions,
        max: std::num::NonZeroUsize,
    ) -> crate::operator::query::Batch<E> {
        if conditions.pass_through || (conditions.stop.is_empty() && conditions.recheck.is_empty())
        {
            return child(max);
        }
        let keys = SortKey::bind_all(partition, layout)?;
        loop {
            if self.finished(partition) {
                return Ok(None);
            }
            let Some(rows) = child(self.demand(max))? else {
                return Ok(None);
            };
            if let Some(left) = &mut self.remaining {
                *left = left.saturating_sub(rows.len()).max(1);
            }
            let mut keep = Vec::with_capacity(rows.len());
            for row in rows {
                if self.keep::<E>(&row, &keys, partition, conditions)? {
                    keep.push(row);
                } else if self.finished(partition) {
                    break;
                }
            }
            if !keep.is_empty() {
                return Ok(Some(keep));
            }
        }
    }
}
