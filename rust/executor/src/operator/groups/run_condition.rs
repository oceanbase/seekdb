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
    group_keys, row_bytes, same_group, Error, MemoryBudget, MemoryLimit, Pull, RowLayout, Run,
    SortKey,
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

pub(crate) fn apply<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    partition: &[SortKey],
    layout: &RowLayout,
    conditions: &WindowConditions,
    budget: &MemoryBudget,
    report: Option<impl FnOnce(u64)>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    if conditions.pass_through || (conditions.stop.is_empty() && conditions.recheck.is_empty()) {
        return run(child);
    }
    let keys = SortKey::bind_all(partition, layout)?;
    let mut stopped = None::<Vec<values::ScalarValue>>;
    let mut memory = budget.reserve();
    let mut removed = 0;
    run(&mut |max| loop {
        if stopped.is_some() && keys.is_empty() {
            return Ok(None);
        }
        let Some(rows) = child(max)? else {
            return Ok(None);
        };
        let mut keep = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(key) = &stopped {
                if same_group(key, &row, &keys)? {
                    continue;
                }
                stopped = None;
                memory.resize(0)?;
            }
            if accepts(&row, &conditions.stop)? {
                if accepts(&row, &conditions.recheck)? {
                    keep.push(row);
                } else if report.is_some() {
                    // A stop bound ends processing for a partition. Only a
                    // failed recheck discards an otherwise eligible result.
                    removed += 1;
                }
            } else {
                let key = group_keys(&row, partition)?;
                memory.resize(row_bytes(&key))?;
                stopped = Some(key);
                if keys.is_empty() {
                    break;
                }
            }
        }
        if !keep.is_empty() {
            return Ok(Some(keep));
        }
    })?;
    if let Some(report) = report.filter(|_| !conditions.recheck.is_empty()) {
        report(removed);
    }
    Ok(())
}
