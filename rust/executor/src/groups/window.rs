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

//! Positional windows share one sorted partition. Evaluate output slots only
//! when pulled, so a LIMIT does not evaluate later rows' offsets.
use super::{
    group_keys, row_bytes, same_group, Error, InputSlot, MemoryBudget, MemoryLimit, Pull,
    RowLayout, Run, ScalarValue, SortKey,
};
use crate::plan::WindowValue;
use sql_error::{Diagnostic, SqlState};

type Row = Vec<ScalarValue>;

#[derive(Default)]
struct Position {
    row: usize,
    peer_start: usize,
    peer_end: usize,
    dense_rank: usize,
}

fn positive(n: i64, state: SqlState, message: &'static str) -> Result<usize, Error> {
    if n <= 0 {
        return Err(Error::Function(Box::new(Diagnostic::error(state, message))));
    }
    Ok(n as usize)
}

impl Position {
    fn evaluate(&self, rows: &[Row], operation: WindowValue) -> Result<ScalarValue, Error> {
        let i = self.row;
        let get = |row: usize, slot: InputSlot| {
            rows.get(row)
                .and_then(|row| row.get(slot.0))
                .cloned()
                .ok_or(Error::MissingInput)
        };
        Ok(match operation {
            WindowValue::RowNumber => ScalarValue::bigint(i as i64 + 1),
            WindowValue::Rank => ScalarValue::bigint(self.peer_start as i64 + 1),
            WindowValue::DenseRank => ScalarValue::bigint(self.dense_rank as i64),
            WindowValue::PercentRank => ScalarValue::double(if rows.len() <= 1 {
                0.0
            } else {
                self.peer_start as f64 / (rows.len() - 1) as f64
            }),
            WindowValue::CumeDist => ScalarValue::double(self.peer_end as f64 / rows.len() as f64),
            WindowValue::Ntile(slot) => {
                let Some(n) = get(0, slot)?.as_i64()? else {
                    return Ok(ScalarValue::NULL);
                };
                let buckets = positive(
                    n,
                    SqlState::INVALID_ARGUMENT_FOR_NTILE,
                    "argument of ntile must be greater than zero",
                )?;
                let size = rows.len() / buckets;
                let extra = rows.len() % buckets;
                let boundary = extra * (size + 1);
                // Leading buckets receive one extra row. When there are more
                // buckets than rows all rows are in this first region.
                let bucket = if i < boundary {
                    i / (size + 1)
                } else {
                    extra + (i - boundary) / size
                };
                ScalarValue::integer((bucket + 1) as i32)
            }
            WindowValue::First(slot) => get(0, slot)?,
            WindowValue::Last(slot) => get(self.peer_end - 1, slot)?,
            WindowValue::Nth(slot, nth) => {
                let Some(n) = get(i, nth)?.as_i64()? else {
                    return Ok(ScalarValue::NULL);
                };
                let n = positive(
                    n,
                    SqlState::INVALID_ARGUMENT_FOR_NTH_VALUE,
                    "argument of nth_value must be greater than zero",
                )?;
                if n > self.peer_end {
                    ScalarValue::NULL
                } else {
                    get(n - 1, slot)?
                }
            }
            WindowValue::Lag(slot) => {
                if i == 0 {
                    ScalarValue::NULL
                } else {
                    get(i - 1, slot)?
                }
            }
            WindowValue::Offset {
                value,
                offset,
                default,
                lead,
            } => {
                let step = match offset {
                    None => 1,
                    Some(slot) => {
                        let Some(n) = get(i, slot)?.as_i64()? else {
                            return Ok(ScalarValue::NULL);
                        };
                        n
                    }
                };
                let target = i as i64 + if lead { step } else { -step };
                if (0..rows.len() as i64).contains(&target) {
                    get(target as usize, value)?
                } else if let Some(slot) = default {
                    get(i, slot)?
                } else {
                    ScalarValue::NULL
                }
            }
        })
    }
}

pub(crate) fn window_rows<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    peers: &[SortKey],
    layout: &RowLayout,
    outputs: &[(InputSlot, WindowValue)],
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    if outputs
        .iter()
        .all(|(_, op)| matches!(op, WindowValue::RowNumber | WindowValue::Lag(_)))
    {
        return super::streaming_rows(child, keys, layout, outputs, budget, run);
    }
    let bound_keys = SortKey::bind_all(keys, layout)?;
    let bound_peers = SortKey::bind_all(peers, layout)?;
    let mut rows = Vec::<Row>::new();
    let mut pending = Vec::<Row>::new().into_iter();
    let mut position = Position::default();
    let mut end = false;
    let mut memory = budget.reserve();
    let mut key_memory = budget.reserve();
    let bytes = |row: &Row| row_bytes(row).saturating_add(size_of::<Row>());
    run(&mut |max| {
        if position.row == rows.len() {
            for row in rows.drain(..) {
                memory.release(bytes(&row));
            }
            position = Position::default();
            let mut partition = None::<Row>;
            loop {
                if pending.len() == 0 {
                    if end {
                        break;
                    }
                    check()?;
                    let Some(batch) = child(max)? else {
                        end = true;
                        break;
                    };
                    for row in &batch {
                        memory.grow(bytes(row))?;
                    }
                    pending = batch.into_iter();
                    continue;
                }
                let row = &pending.as_slice()[0];
                if let Some(ref key) = partition {
                    if !same_group(key, row, &bound_keys)? {
                        break;
                    }
                } else {
                    let key = group_keys(row, keys)?;
                    key_memory.resize(row_bytes(&key))?;
                    partition = Some(key);
                }
                rows.push(pending.next().unwrap());
            }
            key_memory.resize(0)?;
        }
        if rows.is_empty() {
            return Ok(None);
        }
        check()?;
        let count = max.get().min(rows.len() - position.row);
        let mut batch = Vec::with_capacity(count);
        for _ in 0..count {
            if position.row == position.peer_end {
                position.peer_start = position.row;
                position.dense_rank += 1;
                let key = group_keys(&rows[position.row], peers)?;
                key_memory.resize(row_bytes(&key))?;
                position.peer_end += 1;
                while position.peer_end < rows.len()
                    && same_group(&key, &rows[position.peer_end], &bound_peers)?
                {
                    position.peer_end += 1;
                }
                key_memory.resize(0)?;
            }
            let mut row = rows[position.row].clone();
            for &(slot, op) in outputs {
                *row.get_mut(slot.0).ok_or(Error::MissingInput)? = position.evaluate(&rows, op)?;
            }
            position.row += 1;
            batch.push(row);
        }
        Ok(Some(batch))
    })
}
