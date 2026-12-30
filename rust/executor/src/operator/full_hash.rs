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

//! Outer joins must keep a match bit per build row, including duplicate keys.
//! Preserve logical output positions independently of the physical build side.
use crate::operator::memory::{row_bytes, MemoryBudget};
use crate::operator::query::columnar::{ChunkCursor, Columns};
use crate::operator::query::{ColumnPull, PullResult};
use crate::operator::{ExecContext, MemoryLimit, ReadInterruption};
use column_batch::DataChunk;
use physical_expr::{Error, InputSlot};
use sql_types::RowLayout;
use std::num::NonZeroUsize;
use values::ScalarValue;

type Row = Vec<ScalarValue>;

/// Integer bucket chains shared by SELECT and MERGE. NULL keys cannot be
/// probed and are visited in input order after draining non-NULL buckets.
pub struct IntChains {
    heads: Vec<Option<usize>>,
    links: Vec<Option<usize>>,
    first_null: Option<usize>,
}

impl IntChains {
    fn buckets(rows: usize) -> usize {
        rows.max(1024).next_power_of_two()
    }

    pub fn bytes(rows: usize) -> usize {
        (Self::buckets(rows) + rows) * size_of::<Option<usize>>()
    }

    fn bucket(&self, key: i32) -> usize {
        sql_types::postgres::hash_int4(key) as usize & (self.heads.len() - 1)
    }

    pub fn build(keys: impl ExactSizeIterator<Item = Option<i32>>) -> Self {
        let mut index = Self {
            heads: vec![None; Self::buckets(keys.len())],
            links: Vec::with_capacity(keys.len()),
            first_null: None,
        };
        let mut last_null = None;
        for (i, key) in keys.enumerate() {
            let link = match key {
                Some(key) => {
                    let bucket = index.bucket(key);
                    index.heads[bucket].replace(i)
                }
                None => {
                    if let Some(previous) = last_null.replace(i) {
                        index.links[previous] = Some(i);
                    } else {
                        index.first_null = Some(i);
                    }
                    None
                }
            };
            index.links.push(link);
        }
        index
    }

    pub fn first(&self, key: i32) -> Option<usize> {
        self.heads[self.bucket(key)]
    }
    pub fn next(&self, index: usize) -> Option<usize> {
        self.links[index]
    }
    pub fn order(&self) -> impl Iterator<Item = usize> + '_ {
        self.heads
            .iter()
            .copied()
            .chain([self.first_null])
            .flat_map(|head| std::iter::successors(head, |&i| self.next(i)))
    }
}

// A chain entry holds only a bucket fingerprint. The join keys can
// have more bits than the fingerprint, even for one integer column.
fn key(
    row: &[ScalarValue],
    slots: &[(InputSlot, InputSlot)],
    left: bool,
) -> Result<Option<i32>, Error> {
    let mut hash = 0i32;
    for &(l, r) in slots {
        let slot = if left { l } else { r };
        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
        let folded = match value.as_i64() {
            Ok(None) => return Ok(None),
            Ok(Some(n)) => {
                let high = (n >> 32) as i32;
                (n as i32) ^ if n >= 0 { high } else { !high }
            }
            Err(_) => match value.as_float() {
                Ok(None) => return Ok(None),
                Ok(Some(f)) => {
                    let bits = values::float_key(f);
                    (bits ^ (bits >> 32)) as i32
                }
                // Only binary collations permit byte equality. A hash
                // match still requires a comparison of every key field.
                Err(_) => {
                    let Some(bytes) = value.as_bytes()? else {
                        return Ok(None);
                    };
                    sql_types::postgres::hash_bytes_extended(bytes, 0) as i32
                }
            },
        };
        if slots.len() == 1 {
            return Ok(Some(folded));
        }
        hash = hash.rotate_left(1) ^ sql_types::postgres::hash_int4(folded);
    }
    Ok(Some(hash))
}

fn equal_keys(left: &Row, right: &Row, slots: &[(InputSlot, InputSlot)]) -> Result<bool, Error> {
    for &(l, r) in slots {
        let a = left.get(l.0).ok_or(Error::MissingInput)?;
        let b = right.get(r.0).ok_or(Error::MissingInput)?;
        let same = match a.as_i64() {
            Ok(None) => false,
            Ok(Some(n)) => b.as_i64()? == Some(n),
            Err(_) => match a.as_float() {
                Ok(Some(f)) => b.as_float()?.map(values::float_key) == Some(values::float_key(f)),
                Ok(None) => false,
                Err(_) => a.as_bytes()? == b.as_bytes()?,
            },
        };
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A suspended hash join retains the build table and one probe. The link
/// resumes inside a duplicate-key chain, then walks unmatched buckets.
pub(super) struct ProbeState {
    rows: Vec<(Option<i32>, Row, bool)>,
    chains: IntChains,
    saved: crate::operator::memory::Reservation,
    held: crate::operator::memory::Reservation,
    current: Option<(Option<i32>, Row)>,
    link: Option<usize>,
    matched: bool,
    draining: bool,
    bucket: usize,
}

impl ProbeState {
    pub(super) fn build<E>(
        mut build: impl FnMut() -> Result<Option<Row>, E>,
        slots: &[(InputSlot, InputSlot)],
        build_left: bool,
        control: ExecContext<'_>,
        budget: &MemoryBudget,
    ) -> Result<Self, E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut saved = budget.reserve();
        let mut rows = Vec::new();
        while let Some(row) = build()? {
            control.check()?;
            let old = rows.capacity();
            rows.try_reserve(1).map_err(|_| MemoryLimit)?;
            saved.grow((rows.capacity() - old) * size_of::<(Option<i32>, Row, bool)>())?;
            saved.grow(row_bytes(&row))?;
            rows.push((key(&row, slots, build_left)?, row, false));
        }
        saved.grow(IntChains::bytes(rows.len()))?;
        let chains = IntChains::build(rows.iter().map(|r| r.0));
        Ok(Self {
            rows,
            chains,
            saved,
            held: budget.reserve(),
            current: None,
            link: None,
            matched: false,
            draining: false,
            bucket: 0,
        })
    }

    pub(super) fn pull<E>(
        &mut self,
        mut probe_next: impl FnMut() -> Result<Option<Row>, E>,
        slots: &[(InputSlot, InputSlot)],
        widths: (usize, usize),
        build_left: bool,
        output: physical_plan::JoinOutput,
        preserve_right: bool,
        emit_build_once: bool,
        control: ExecContext<'_>,
        limit: NonZeroUsize,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let Self {
            rows,
            chains,
            saved,
            held,
            current,
            link,
            matched,
            draining,
            bucket,
        } = self;
        use physical_plan::JoinOutput;
        let exclude = output == JoinOutput::Anti;
        if exclude && (!build_left || preserve_right || emit_build_once) {
            return Err(Error::InvalidProgram.into());
        }
        // JoinOutput and left_nulls describe logical sides. The hash table
        // can hold either side, including the preserved input of a right join.
        let preserve_left = exclude || matches!(output, JoinOutput::PreserveLeft { .. });
        let (preserve_build, preserve_probe) = if build_left {
            (preserve_left, preserve_right)
        } else {
            (preserve_right, preserve_left)
        };
        let combine = |out: &mut Row, build: Option<&Row>, probe: Option<&Row>| {
            let (l, r) = if build_left {
                (build, probe)
            } else {
                (probe, build)
            };

            if let Some(l) = l {
                out.extend_from_slice(l);
            } else {
                out.resize(widths.0, ScalarValue::NULL);
            }
            if let Some(r) = r {
                out.extend_from_slice(r);
            } else {
                out.resize(widths.0 + widths.1, ScalarValue::NULL);
            }
        };
        // Only the predicate needs a contiguous candidate. Retire the
        // payload as soon as the column writers have copied the last use.
        let mut pair = Vec::new();
        while columns.len() < limit.get() {
            control.check()?;
            if *draining {
                while link.is_none() && *bucket <= chains.heads.len() {
                    *link = chains
                        .heads
                        .get(*bucket)
                        .copied()
                        .unwrap_or(chains.first_null);
                    *bucket += 1;
                }
                let Some(i) = *link else { break };
                *link = chains.next(i);
                let build = std::mem::take(&mut rows[i].1);
                let more = if rows[i].2 {
                    true
                } else if exclude {
                    columns.append(&build)?
                } else {
                    combine(&mut pair, Some(&build), None);
                    let more = columns.append(&pair)?;
                    pair.clear();
                    more
                };
                saved.release(row_bytes(&build));
                if !more {
                    break;
                }
                continue;
            }
            if current.is_none() {
                let Some(row) = probe_next()? else {
                    if !preserve_build {
                        break;
                    }
                    *draining = true;
                    continue;
                };
                held.resize(row_bytes(&row))?;
                let k = key(&row, slots, !build_left)?;
                *link = k.and_then(|n| chains.first(n));
                *current = Some((k, row));
                *matched = false;
            }
            let (k, probe) = current.as_ref().ok_or(Error::InvalidRow)?;
            let mut more = true;
            if let Some(i) = *link {
                *link = chains.next(i);
                let (candidate, build, seen) = &mut rows[i];
                if candidate != k || ((emit_build_once || exclude) && *seen) {
                    continue;
                }
                // Derived equality paths need not retain a redundant ON
                // expression. Verify every key before accepting a match.
                let (left, right) = if build_left {
                    (&*build, probe)
                } else {
                    (probe, &*build)
                };
                if !equal_keys(left, right, slots)? {
                    continue;
                }
                combine(&mut pair, Some(build), Some(probe));
                if accept(&pair)? {
                    *seen = true;
                    *matched = true;
                    if !exclude {
                        more = columns.append(if emit_build_once { build } else { &pair })?;
                    }
                }
                pair.clear();
            }
            if link.is_none() {
                if preserve_probe && !*matched {
                    combine(&mut pair, None, Some(probe));
                    more = columns.append(&pair)?;
                    pair.clear();
                }
                *current = None;
                held.resize(0)?;
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}

/// A cardinality-only hash join stores one integer counter per distinct
/// non-null key. A probe can span batches without retaining either tuple.
pub(super) struct Counts {
    probe: ChunkCursor,
    remaining: usize,
    entries: std::collections::HashMap<i64, usize>,
    _held: crate::operator::memory::Reservation,
}
impl Counts {
    pub(super) fn build<E>(
        keys: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        control: ExecContext<'_>,
        budget: &MemoryBudget,
    ) -> Result<Self, E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut entries = std::collections::HashMap::new();
        let mut held = budget.reserve();
        let mut chunk = DataChunk::default();
        while keys(NonZeroUsize::new(64).unwrap(), &mut chunk)? == PullResult::Data {
            control.check()?;
            let ([keys], [column]) = (chunk.columns(), layout.columns()) else {
                return Err(Error::InvalidProgram.into());
            };
            for position in chunk.rows().iter(chunk.physical_len()) {
                let key = keys.read(&column.sql_type, position).map_err(Error::from)?;
                let Some(n) = key.as_i64().map_err(Error::from)? else {
                    continue;
                };
                if !entries.contains_key(&n) && entries.len() == entries.capacity() {
                    entries.try_reserve(1).map_err(|_| MemoryLimit)?;
                    held.resize(entries.capacity() * 24)?;
                }
                *entries.entry(n).or_insert(0usize) += 1;
            }
        }
        Ok(Self {
            probe: ChunkCursor::default(),
            remaining: 0,
            entries,
            _held: held,
        })
    }

    pub(super) fn next<E>(
        &mut self,
        input: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        slot: InputSlot,
        control: ExecContext<'_>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        while columns.len() < max.get() {
            control.check()?;
            if self.remaining == 0 {
                let Some(value) = self.probe.next_value(input, layout, max, slot.0)? else {
                    break;
                };
                let key = value.as_i64().map_err(Error::from)?;
                self.remaining = key.and_then(|n| self.entries.get(&n)).copied().unwrap_or(0);
            }
            while self.remaining > 0 {
                self.remaining -= 1;
                if !columns.append(&[])? || columns.len() == max.get() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}
