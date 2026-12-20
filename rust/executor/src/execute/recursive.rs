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

//! Breadth-first recursive UNION for a filtered projection of the work table.
use super::*;
use scalar::PhysicalExpr;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

pub(super) fn iterate<E: From<Error> + From<crate::MemoryLimit>>(
    anchor: &mut Pull<'_, E>,
    distinct: bool,
    predicates: &[Arc<PhysicalExpr>],
    expressions: &[Arc<PhysicalExpr>],
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    // One invocation per rescan. Queue the anchor before expanding any
    // row, and put each successor behind all remaining rows of its level.
    let mut work = VecDeque::<Vec<ScalarValue>>::new();
    let mut seen = HashSet::new();
    let mut retained = memory.reserve();
    let mut queued = memory.reserve();
    let mut size = 0usize;
    let mut key = Vec::new();
    let mut seeding = true;
    let outer = eval.outer.unwrap_or_default();
    let mut inputs = outer.to_vec();
    run(&mut |max| loop {
        check()?;
        let batch = if seeding {
            let Some(rows) = anchor(max)? else {
                seeding = false;
                continue;
            };
            rows
        } else {
            let Some(row) = work.pop_front() else {
                return Ok(None);
            };
            size -= row_bytes(&row);
            queued.resize(size)?;
            inputs.truncate(outer.len());
            inputs.extend(row);
            let mut keep = true;
            for test in predicates {
                let value = test.evaluate_with_values(&inputs, params, eval)?;
                if value.truth().map_err(Error::from)? != scalar::Truth::True {
                    keep = false;
                    break;
                }
            }
            if !keep {
                continue;
            }
            let next = expressions
                .iter()
                .map(|e| e.evaluate_with_values(&inputs, params, eval))
                .collect::<Result<Vec<_>, _>>()?;
            vec![next]
        };
        let mut output = Vec::with_capacity(batch.len());
        for row in batch {
            if distinct {
                key.clear();
                for field in &row {
                    crate::groups::append_field_key(&mut key, field)?;
                }
                if seen.contains(&key) {
                    continue;
                }
                retained.grow(key.len() + std::mem::size_of::<Vec<u8>>())?;
                seen.insert(key.clone());
            }
            let copy = row.clone();
            queued.grow(row_bytes(&copy))?;
            size += row_bytes(&copy);
            work.push_back(copy);
            output.push(row);
        }
        if !output.is_empty() {
            return Ok(Some(output));
        }
    })
}
