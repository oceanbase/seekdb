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
    if let Some(sample) = &mut stats { sample.base.loops += 1; }
    while let Some(row) = scan.advance()? {
        check()?;
        if let Some(sample) = &mut stats { sample.base.rows += 1; }
        let row = row.into_row_values(layout).map_err(Error::from)?;
        let value = row.get(key).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
        if let Some(k) = value {
            indexed.grow(row_bytes(&row) + size_of::<i64>() + size_of::<Vec<Vec<ScalarValue>>>())?;
            index.entry(k).or_default().push(row);
        }
    }
    Ok(index)
}

pub(super) fn iterate<R: StatementReader>(
    anchor: &mut Pull<'_, R::Error>,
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
    check: &dyn Fn() -> Result<(), R::Error>,
    mut stats: Option<&mut crate::operator::RecursiveStats>,
    io_owner: Option<crate::operator::ScanOwner<'_>>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let base = joined.map(|(_, table)| reader.prepare(table)).transpose()?;
    let mut cursor = None;
    let mut index = None;
    let mut indexed = memory.reserve();
    let mut matches = None;
    let mut next_match = 0;
    let mut ordered_level = None;
    let mut current = Vec::new();
    // One invocation per rescan. Queue the anchor before expanding any
    // row, and put each successor behind all remaining rows of its level.
    let mut work = VecDeque::<WorkRow>::new();
    let mut depth = 0i64;
    let width = expressions.len();
    let mut seen = HashSet::new();
    let mut retained = memory.reserve();
    let mut queued = memory.reserve();
    let mut key = Vec::new();
    let mut seeding = true;
    let outer = eval.outer.unwrap_or_default();
    let mut inputs = outer.to_vec();
    run(&mut |max| loop {
        check()?;
        let batch = if seeding {
            let Some(rows) = anchor(max)? else {
                // LIMIT can stop on the anchor without ever entering this scan.
                if let Some(sample) = &mut stats { sample.work.loops += 1; }
                seeding = false;
                continue;
            };
            rows
        } else {
            inputs.truncate(outer.len());
            if let (Some((position, _)), Some(table)) = (joined, &base) {
                // Resume the same scan across pulls. The current work
                // row stays charged until every match has been consumed.
                if current.is_empty() {
                    let Some(front) = work.front() else { return Ok(None) };
                    let open = || match io_owner {
                        Some(owner) => reader.measured_scan(table, ScanBounds::Full, owner),
                        None => reader.scan(table, ScanBounds::Full),
                    };
                    if let Some((key, _)) = lookup {
                        if index.is_none() {
                            let scan = open()?;
                            index = Some(build_lookup(scan, R::layout(table), key, check, &mut indexed, stats.as_deref_mut())?);
                        }
                        if ordered_level != Some(front.level) {
                            // At a level boundary no successors of this level
                            // have been queued yet. Keep equal-key peers stable.
                            ordered_level = Some(front.level);
                            work.make_contiguous().sort_by_key(|row| row.probe);
                        }
                        matches = work.front().ok_or(Error::MissingInput)?.probe;
                        next_match = 0;
                    } else {
                        cursor = Some(open()?);
                        if let Some(sample) = &mut stats { sample.base.loops += 1; }
                    }
                    let WorkRow { values: row, level, .. } = work.pop_front().ok_or(Error::MissingInput)?;
                    if let Some(sample) = &mut stats { sample.work.rows += 1; }
                    depth = level.checked_add(1).ok_or(Error::ProgramLimit)?;
                    current = row;
                }
                let values = if lookup.is_some() {
                    let index = index.as_ref().ok_or(Error::MissingInput)?;
                    let item = matches.and_then(|k| index.get(&k)).and_then(|rows| rows.get(next_match));
                    next_match += 1;
                    item.cloned()
                } else {
                    cursor.as_mut().ok_or(Error::MissingInput)?.advance()?
                        .map(|row| row.into_row_values(R::layout(table))).transpose().map_err(Error::from)?
                };
                let Some(values) = values else {
                    cursor = None;
                    queued.release(row_bytes(&current) + size_of::<WorkRow>());
                    current.clear();
                    continue;
                };
                if lookup.is_none() {
                    if let Some(sample) = &mut stats { sample.base.rows += 1; }
                }
                if *position == 0 {
                    inputs.extend(values);
                    inputs.extend_from_slice(&current[..width]);
                } else {
                    inputs.extend_from_slice(&current[..width]);
                    inputs.extend(values);
                }
            } else {
                let Some(WorkRow { values: row, level, .. }) = work.pop_front() else { return Ok(None) };
                depth = level.checked_add(1).ok_or(Error::ProgramLimit)?;
                if let Some(sample) = &mut stats { sample.work.rows += 1; }
                queued.release(row_bytes(&row) + size_of::<WorkRow>());
                current = row;
                inputs.extend_from_slice(&current[..width]);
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
                if keep { sample.produced += 1; } else { sample.rejected += 1; }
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
        for mut row in batch {
            if row.len() != width { return Err(Error::InvalidRow.into()); }
            if let Some(state) = traversal {
                let parent = if seeding { &[][..] } else { &current[width..] };
                state.extend(&mut row, parent, depth)?;
            }
            if distinct {
                key.clear();
                for field in &row {
                    crate::operator::groups::append_field_key(&mut key, field)?;
                }
                if seen.contains(&key) {
                    continue;
                }
                retained.grow(key.len() + std::mem::size_of::<Vec<u8>>())?;
                seen.insert(key.clone());
            }
            if traversal.is_none_or(|t| t.expandable(&row)) {
                // Validate the probe once, before sorting. A conversion
                // failure must never turn into a NULL comparison key.
                let probe = match lookup {
                    Some((_, slot)) => row.get(slot).ok_or(Error::MissingInput)?
                        .as_i64().map_err(Error::from)?,
                    None => None,
                };
                let values = row.clone();
                queued.grow(row_bytes(&values) + size_of::<WorkRow>())?;
                work.push_back(WorkRow { values, level: depth, probe });
            }
            output.push(row);
        }
        if !output.is_empty() {
            return Ok(Some(output));
        }
    })
}
