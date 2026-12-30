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
use physical_expr::PhysicalExpr;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

struct WorkRow {
    values: Vec<ScalarValue>,
    level: i64,
    probe: Option<i64>,
}

type Lookup = std::collections::BTreeMap<i64, Vec<Vec<ScalarValue>>>;

// Keep the cursor loan and its borrowed rows local. Only owned values
// outlive the scan and can be read by later recursive pulls.
fn build_lookup<C: Cursor>(
    mut scan: C,
    layout: &RowLayout,
    key: usize,
    check: &dyn Fn() -> Result<(), C::Error>,
    indexed: &mut crate::operator::memory::Reservation,
    mut stats: Option<&mut crate::operator::RecursiveStats>,
) -> Result<Lookup, C::Error>
where
    C::Error: From<Error> + From<crate::operator::MemoryLimit>,
{
    let mut index = Lookup::new();
    if let Some(sample) = &mut stats {
        sample.base.loops += 1;
    }
    while let Some(row) = scan.advance()? {
        check()?;
        if let Some(sample) = &mut stats {
            sample.base.rows += 1;
        }
        let row = row.into_row_values(layout).map_err(Error::from)?;
        let value = row
            .get(key)
            .ok_or(Error::MissingInput)?
            .as_i64()
            .map_err(Error::from)?;
        if let Some(k) = value {
            indexed
                .grow(row_bytes(&row) + size_of::<i64>() + size_of::<Vec<Vec<ScalarValue>>>())?;
            index.entry(k).or_default().push(row);
        }
    }
    Ok(index)
}

use crate::operator::memory::Reservation;

/// Queue an anchor before expanding any row. A pull may end between
/// levels, inside the anchor, or halfway through one row's base matches.
pub(super) struct Recursive<E> {
    cursor: Option<OwnedScan<E>>,
    index: Option<Lookup>,
    indexed: Reservation,
    matches: Option<i64>,
    next_match: usize,
    ordered_level: Option<i64>,
    current: Row,
    work: VecDeque<WorkRow>,
    depth: i64,
    seen: HashSet<Vec<u8>>,
    retained: Reservation,
    queued: Reservation,
    slots: Reservation,
    seeding: bool,
}

impl<E> Recursive<E> {
    pub(super) fn new(memory: &MemoryBudget) -> Self {
        Self {
            cursor: None,
            index: None,
            indexed: memory.reserve(),
            matches: None,
            next_match: 0,
            ordered_level: None,
            current: Vec::new(),
            work: VecDeque::new(),
            depth: 0,
            seen: HashSet::new(),
            retained: memory.reserve(),
            queued: memory.reserve(),
            slots: memory.reserve(),
            seeding: true,
        }
    }

    pub(super) fn next<R: StatementReader<Error = E>>(
        &mut self,
        anchor: &mut Pull<'_, E>,
        reader: &R,
        lookup: Option<(usize, usize)>,
        traversal: Option<&physical_expr::traversal::Traversal>,
        joined: Option<&(usize, R::Table)>,
        distinct: bool,
        predicates: &[Arc<PhysicalExpr>],
        expressions: &[Arc<PhysicalExpr>],
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        memory: &MemoryBudget,
        check: &dyn Fn() -> Result<(), E>,
        mut stats: Option<&mut crate::operator::RecursiveStats>,
        max: NonZeroUsize,
    ) -> Batch<E>
    where
        E: From<Error> + From<crate::operator::MemoryLimit> + From<ReadInterruption>,
    {
        let width = expressions.len();
        // The seed already returns batches. Accumulate its single-row
        // successors up to the current demand without expanding past it.
        let mut output = Vec::new();
        let mut bytes = 0usize;
        let mut key = Vec::new();
        let outer = eval.outer.unwrap_or_default();
        let mut inputs = outer.to_vec();
        loop {
            check()?;
            let mut parent = Vec::new();
            let batch = if self.seeding {
                let Some(rows) = anchor(max)? else {
                    // LIMIT can stop on the anchor without ever entering this scan.
                    if let Some(sample) = &mut stats {
                        sample.work.loops += 1;
                    }
                    self.seeding = false;
                    continue;
                };
                rows
            } else {
                inputs.truncate(outer.len());
                if let Some((position, table)) = joined {
                    // Resume the same scan across pulls. The current work
                    // row stays charged until every match has been consumed.
                    if self.current.is_empty() {
                        let Some(front) = self.work.front() else {
                            return Ok((!output.is_empty()).then_some(output));
                        };
                        if let Some((key, _)) = lookup {
                            if self.index.is_none() {
                                let base = reader.prepare(table)?;
                                let scan = reader.scan(&base, ScanBounds::Full)?;
                                self.index = Some(build_lookup(
                                    scan,
                                    R::layout(&base),
                                    key,
                                    check,
                                    &mut self.indexed,
                                    stats.as_deref_mut(),
                                )?);
                            }
                            if self.ordered_level != Some(front.level) {
                                // At a level boundary no successors of this level
                                // have been self.queued yet. Keep equal-key peers stable.
                                self.ordered_level = Some(front.level);
                                self.work.make_contiguous().sort_by_key(|row| row.probe);
                            }
                            self.matches = self.work.front().ok_or(Error::MissingInput)?.probe;
                            self.next_match = 0;
                        } else {
                            self.cursor = Some(reader.resume_scan(
                                memory,
                                table,
                                None,
                                None,
                                ScanBounds::Full,
                                None,
                            )?);
                            if let Some(sample) = &mut stats {
                                sample.base.loops += 1;
                            }
                        }
                        let WorkRow {
                            values: row, level, ..
                        } = self.work.pop_front().ok_or(Error::MissingInput)?;
                        if let Some(sample) = &mut stats {
                            sample.work.rows += 1;
                        }
                        self.depth = level.checked_add(1).ok_or(Error::ProgramLimit)?;
                        self.current = row;
                    }
                    let values = if lookup.is_some() {
                        let entries = self.index.as_ref().ok_or(Error::MissingInput)?;
                        let item = self
                            .matches
                            .and_then(|k| entries.get(&k))
                            .and_then(|rows| rows.get(self.next_match));
                        self.next_match += 1;
                        item.cloned()
                    } else {
                        self.cursor
                            .as_mut()
                            .ok_or(Error::MissingInput)?
                            .next()
                            .transpose()?
                    };
                    let Some(values) = values else {
                        self.cursor = None;
                        self.queued.release(row_bytes(&self.current));
                        self.current = Vec::new();
                        continue;
                    };
                    if lookup.is_none() {
                        if let Some(sample) = &mut stats {
                            sample.base.rows += 1;
                        }
                    }
                    if *position == 0 {
                        inputs.extend(values);
                        inputs.extend_from_slice(&self.current[..width]);
                    } else {
                        inputs.extend_from_slice(&self.current[..width]);
                        inputs.extend(values);
                    }
                } else {
                    let Some(WorkRow {
                        values: row, level, ..
                    }) = self.work.pop_front()
                    else {
                        return Ok((!output.is_empty()).then_some(output));
                    };
                    self.depth = level.checked_add(1).ok_or(Error::ProgramLimit)?;
                    if let Some(sample) = &mut stats {
                        sample.work.rows += 1;
                    }
                    self.queued.release(row_bytes(&row));
                    inputs.extend_from_slice(&row[..width]);
                    parent = row;
                }
                let mut keep = true;
                for test in predicates {
                    let value = test.evaluate_with_values(&inputs, params, eval)?;
                    if value.truth().map_err(Error::from)? != values::Truth::True {
                        keep = false;
                        break;
                    }
                }
                if let Some(sample) = &mut stats {
                    if keep {
                        sample.produced += 1;
                    } else {
                        sample.rejected += 1;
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
            output.reserve(batch.len());
            for mut row in batch {
                if row.len() != width {
                    return Err(Error::InvalidRow.into());
                }
                if let Some(state) = traversal {
                    let parent = if self.seeding {
                        &[][..]
                    } else if joined.is_none() {
                        &parent[width..]
                    } else {
                        &self.current[width..]
                    };
                    state.extend(&mut row, parent, self.depth)?;
                }
                if distinct {
                    key.clear();
                    for field in &row {
                        crate::operator::groups::append_field_key(&mut key, field)?;
                    }
                    if self.seen.contains(&key) {
                        continue;
                    }
                    self.retained
                        .grow(key.len() + std::mem::size_of::<Vec<u8>>())?;
                    self.seen.insert(key.clone());
                }
                if traversal.is_none_or(|t| t.expandable(&row)) {
                    // Validate the probe once, before sorting. A conversion
                    // failure must never turn into a NULL comparison key.
                    let probe = match lookup {
                        Some((_, slot)) => row
                            .get(slot)
                            .ok_or(Error::MissingInput)?
                            .as_i64()
                            .map_err(Error::from)?,
                        None => None,
                    };
                    let values = row.clone();
                    self.queued.grow(row_bytes(&values))?;
                    if self.work.len() == self.work.capacity() {
                        // A deque keeps its slots as the frontier shrinks.
                        // Their charge lasts as long as the allocation.
                        let more = self.work.len().max(1);
                        let bytes = self
                            .work
                            .len()
                            .saturating_add(more)
                            .saturating_mul(size_of::<WorkRow>());
                        self.slots.resize(bytes)?;
                        self.work
                            .try_reserve_exact(more)
                            .map_err(|_| crate::operator::MemoryLimit)?;
                        self.slots
                            .resize(self.work.capacity().saturating_mul(size_of::<WorkRow>()))?;
                    }
                    self.work.push_back(WorkRow {
                        values,
                        level: self.depth,
                        probe,
                    });
                }
                bytes = bytes.saturating_add(row_bytes(&row));
                output.push(row);
            }
            if !output.is_empty()
                && (self.seeding || output.len() == max.get() || bytes >= columnar::SCAN_BYTES)
            {
                return Ok(Some(output));
            }
        }
    }
}
