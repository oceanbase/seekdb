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
use crate::operator::query::{Pull, Run};
use crate::operator::memory::{row_bytes, MemoryBudget};
use crate::operator::{ExecContext, MemoryLimit, ReadInterruption};
use physical_expr::{Error, InputSlot};
use std::num::NonZeroUsize;
use values::ScalarValue;

type Row = Vec<ScalarValue>;
type BuildRow = (Option<i32>, Row, bool);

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

    /// Estimate a full join retaining one integer per row, including hash chains.
    /// The vector grows geometrically as ProbeState receives input.
    pub fn single_key_build_bytes(rows: usize) -> f64 {
        let Some(capacity) = rows.max(4).checked_next_power_of_two() else {
            return f64::INFINITY;
        };
        if capacity > usize::MAX / size_of::<BuildRow>() {
            return f64::INFINITY;
        }
        let fixed = capacity * size_of::<BuildRow>();
        let row = size_of::<ScalarValue>() as f64;
        fixed as f64 + Self::bytes(rows) as f64 + rows as f64 * row
    }

    fn bucket(&self, key: i32) -> usize {
        sql_types::postgres::hash_int4(key) as usize & (self.heads.len() - 1)
    }

    pub fn build(keys: impl ExactSizeIterator<Item = Option<i32>>) -> Self {
        let buckets = Self::buckets(keys.len());
        Self::with_buckets(keys, buckets)
    }

    fn with_buckets(keys: impl ExactSizeIterator<Item = Option<i32>>, buckets: usize) -> Self {
        let mut index = Self {
            heads: vec![None; buckets],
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
fn key(row: &[ScalarValue], slots: &[(InputSlot, InputSlot)], left: bool) -> Result<Option<i32>, Error> {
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
                    let Some(bytes) = value.as_bytes()? else { return Ok(None) };
                    sql_types::postgres::hash_bytes_extended(bytes, 0) as i32
                }
            },
        };
        if slots.len() == 1 { return Ok(Some(folded)); }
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
        if !same { return Ok(false); }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute<E>(
    left: &mut Pull<'_, E>,
    mut right: impl FnMut() -> Result<Option<Row>, E>,
    slots: &[(InputSlot, InputSlot)],
    widths: (usize, usize),
    build_left: bool,
    output: physical_plan::JoinOutput,
    preserve_right: bool,
    emit_build_once: bool,
    built: impl FnOnce(usize),
    control: ExecContext<'_>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E>
where
    E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
{
    let mut next_left = || match left(NonZeroUsize::MIN)? {
        Some(mut rows) if rows.len() == 1 => Ok::<_, E>(rows.pop()),
        None => Ok(None),
        _ => Err(Error::InvalidRow.into()),
    };
    let mut state = ProbeState::build(
        || if build_left { next_left() } else { right() }, slots, build_left, control, budget,
    )?;
    built(state.rows.len());
    run(&mut |limit| state.pull(
        || if build_left { right() } else { next_left() }, slots, widths, build_left,
        output, preserve_right, emit_build_once, control, limit, &mut accept,
    ))
}

/// A suspended hash join retains the build table and one probe. The link
/// resumes inside a duplicate-key chain, then walks unmatched buckets.
pub(super) struct ProbeState {
    rows: Vec<BuildRow>,
    chains: IntChains,
    _saved: crate::operator::memory::Reservation,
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
        slots: &[(InputSlot, InputSlot)], build_left: bool,
        control: ExecContext<'_>, budget: &MemoryBudget,
    ) -> Result<Self, E>
    where E: From<Error> + From<MemoryLimit> + From<ReadInterruption> {
        let mut saved = budget.reserve();
        let mut rows = Vec::new();
        while let Some(row) = build()? {
            control.check()?;
            let old = rows.capacity();
            rows.try_reserve(1).map_err(|_| MemoryLimit)?;
            saved.grow((rows.capacity() - old) * size_of::<BuildRow>())?;
            saved.grow(row_bytes(&row))?;
            rows.push((key(&row, slots, build_left)?, row, false));
        }
        // The bucket directory is optional space. Rows, match bits and
        // links must survive until the probe and unmatched drain finish.
        // Use the largest power of two that fits the hash target, with
        // one bucket for progress even when a single tuple exceeds it.
        let mut buckets = IntChains::buckets(rows.len());
        if let Some(target) = budget.hash_target {
            let heads = (target / size_of::<Option<usize>>()).max(1);
            buckets = buckets.min(1 << heads.ilog2());
        }
        saved.grow((buckets + rows.len()) * size_of::<Option<usize>>())?;
        let chains = IntChains::with_buckets(rows.iter().map(|r| r.0), buckets);
        Ok(Self {
            rows, chains, _saved: saved, held: budget.reserve(), current: None,
            link: None, matched: false, draining: false, bucket: 0,
        })
    }

    pub(super) fn pull<E>(
        &mut self, mut probe_next: impl FnMut() -> Result<Option<Row>, E>,
        slots: &[(InputSlot, InputSlot)], widths: (usize, usize), build_left: bool,
        output: physical_plan::JoinOutput, preserve_right: bool, emit_build_once: bool,
        control: ExecContext<'_>, limit: NonZeroUsize,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
    ) -> Result<Option<Vec<Row>>, E>
    where E: From<Error> + From<MemoryLimit> + From<ReadInterruption> {
        let Self { rows, chains, held, current, link, matched, draining, bucket, .. } = self;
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
        let combine = |build: Option<&Row>, probe: Option<&Row>| {
            let (l, r) = if build_left {
                (build, probe)
            } else {
                (probe, build)
            };
            let mut out = Vec::with_capacity(widths.0 + widths.1);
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
            out
        };
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            control.check()?;
            if *draining {
                while link.is_none() && *bucket <= chains.heads.len() {
                    *link = chains.heads.get(*bucket).copied().unwrap_or(chains.first_null);
                    *bucket += 1;
                }
                let Some(i) = *link else { break };
                *link = chains.next(i);
                if !rows[i].2 {
                    batch.push(if exclude { rows[i].1.clone() } else { combine(Some(&rows[i].1), None) });
                }
                continue;
            }
            if current.is_none() {
                let Some(row) = probe_next()? else {
                    if !preserve_build { break; }
                    *draining = true;
                    continue;
                };
                held.resize(row_bytes(&row))?;
                let k = key(&row, slots, !build_left)?;
                *link = k.and_then(|n| chains.first(n));
                *current = Some((k, row));
                *matched = false;
            }
            let Some((k, probe)) = current.as_ref() else {
                return Err(Error::InvalidRow.into());
            };
            if let Some(i) = *link {
                *link = chains.next(i);
                let (candidate, build, seen) = &mut rows[i];
                if candidate != k || ((emit_build_once || exclude) && *seen) {
                    continue;
                }
                // Derived equality paths need not retain a redundant ON
                // expression. Verify every key before accepting a match.
                let (left, right) = if build_left { (&*build, probe) } else { (probe, &*build) };
                if !equal_keys(left, right, slots)? { continue; }
                let row = combine(Some(build), Some(probe));
                if accept(&row)? {
                    *seen = true;
                    *matched = true;
                    if !exclude {
                        batch.push(if emit_build_once { build.clone() } else { row });
                    }
                }
            } else {
                if preserve_probe && !*matched {
                    batch.push(combine(None, Some(probe)));
                }
                *current = None;
                held.resize(0)?;
            }
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
}

/// A cardinality-only hash join stores one integer counter per distinct
/// non-null key. A probe can span batches without retaining either tuple.
pub(super) struct Counts {
    entries: CountIndex,
    _held: crate::operator::memory::Reservation,
}

type CountIndex = ProbeIndex<std::collections::HashMap<i64, usize>>;

/// A complete build can trade hash lookup for binary search without
/// changing duplicate counts or rescanning the input for each probe.
pub(super) enum ProbeIndex<Table: IntoIterator> {
    Hashed(Table),
    Sorted(Vec<Table::Item>),
}

impl<Table: IntoIterator> ProbeIndex<Table>
where Table::Item: Ord {
    pub(super) fn new(
        count: usize, table: Table, table_bytes: usize, memory: &mut crate::operator::Reservation,
    ) -> Self {
        // Both allocations must fit during conversion. Moving keys into
        // the array retains their payloads, so only release the hash slots.
        let bytes = count.saturating_mul(size_of::<Table::Item>());
        if !memory.exceeds_hash_target(0) || bytes >= table_bytes || memory.grow(bytes).is_err() {
            return Self::Hashed(table);
        }
        let mut sorted = Vec::new();
        if sorted.try_reserve_exact(count).is_err() {
            memory.release(bytes);
            return Self::Hashed(table);
        }
        sorted.extend(table);
        memory.release(table_bytes);
        sorted.sort_unstable();
        Self::Sorted(sorted)
    }
}

impl CountIndex {
    fn count(&self, key: i64) -> usize {
        match self {
            Self::Hashed(map) => map.get(&key).copied().unwrap_or(0),
            Self::Sorted(rows) => rows.binary_search_by_key(&key, |row| row.0)
                .map_or(0, |i| rows[i].1),
        }
    }
}

impl Counts {
    pub(super) fn build<E, T, I>(
        keys: &mut Pull<'_, E>,
        control: ExecContext<'_>,
        budget: &MemoryBudget,
        node: &physical_plan::Operator<T, I>,
    ) -> Result<Self, E>
    where
        E: From<Error> + From<MemoryLimit> + From<ReadInterruption>,
    {
        let mut entries = std::collections::HashMap::new();
        let mut held = budget.reserve();
        let mut read = 0;
        while let Some(rows) = keys(NonZeroUsize::new(64).unwrap())? {
            control.check()?;
            read += rows.len() as u64;
            for row in rows {
                let [key] = row.as_slice() else {
                    return Err(Error::InvalidProgram.into());
                };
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
        if let Some(metrics) = control.metrics {
            metrics.record_build(node, read, Some(entries.len()));
        }
        let index = CountIndex::new(entries.len(), entries, held.bytes(), &mut held);
        Ok(Self { entries: index, _held: held })
    }

    pub(super) fn probe<E>(
        &self,
        input: &mut Pull<'_, E>,
        slot: InputSlot,
        control: ExecContext<'_>,
        run: &mut Run<'_, E>,
    ) -> Result<(), E>
    where
        E: From<Error> + From<ReadInterruption>,
    {
        let mut remaining = 0;
        run(&mut |max| {
            let mut output = Vec::new();
            while output.len() < max.get() {
                control.check()?;
                if remaining == 0 {
                    let Some(rows) = input(NonZeroUsize::MIN)? else {
                        break;
                    };
                    let [row] = rows.as_slice() else {
                        return Err(Error::InvalidProgram.into());
                    };
                    let key = row
                        .get(slot.0)
                        .ok_or(Error::MissingInput)?
                        .as_i64()
                        .map_err(Error::from)?;
                    remaining = key.map_or(0, |n| self.entries.count(n));
                }
                let take = remaining.min(max.get() - output.len());
                output.resize_with(output.len() + take, Vec::new);
                remaining -= take;
            }
            Ok((!output.is_empty()).then_some(output))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Failure;

    impl From<MemoryLimit> for Failure {
        fn from(_: MemoryLimit) -> Self { Self }
    }

    impl From<Error> for Failure {
        fn from(_: Error) -> Self { Self }
    }

    impl From<ReadInterruption> for Failure {
        fn from(_: ReadInterruption) -> Self { Self }
    }

    fn row(key: Option<i64>) -> Row {
        vec![key.map_or(ScalarValue::NULL, ScalarValue::bigint)]
    }

    #[test]
    fn full_join_resumes_collisions_and_drains_unmatched_rows_at_both_targets() {
        let slots = [(InputSlot(0), InputSlot(0))];
        let limit = 64 * 1024;
        for (target, buckets) in [(size_of::<Option<usize>>(), 1), (limit, 1024)] {
            let control = ExecContext::default().with_sort_target(4096).with_hash_target(target);
            let budget = MemoryBudget::new(limit, None).for_execution(control);
            let mut build = [Some(1), Some(1), None, Some(3)].into_iter().map(row);
            let mut state = ProbeState::build(
                || Ok::<_, Failure>(build.next()), &slots, false, control, &budget,
            ).unwrap();
            assert_eq!(state.chains.heads.len(), buckets);
            let mut probes = [None, Some(1), Some(2)].into_iter().map(row);
            let mut pairs = Vec::new();
            while let Some(batch) = state.pull(
                || Ok::<_, Failure>(probes.next()), &slots, (1, 1), false,
                physical_plan::JoinOutput::PreserveLeft { null_width: 1 }, true, false,
                control, NonZeroUsize::MIN, |_| Ok(true),
            ).unwrap() {
                assert_eq!(batch.len(), 1);
                pairs.push((batch[0][0].as_i64().unwrap(), batch[0][1].as_i64().unwrap()));
            }
            pairs.sort_unstable();
            assert_eq!(pairs, [
                (None, None), (None, None), (None, Some(3)),
                (Some(1), Some(1)), (Some(1), Some(1)), (Some(2), None),
            ]);
            drop(state);
            budget.reserve().grow(limit).unwrap();
        }
    }

    #[test]
    fn compressed_counts_keep_duplicate_multiplicity_and_ignore_nulls() {
        for target in [1, 4096] {
            let control = ExecContext::default().with_hash_target(target);
            let budget = MemoryBudget::from_context(control);
            let mut input = Some([Some(2), Some(2), None, Some(1)].into_iter().map(row).collect());
            let counts = Counts::build(
                &mut |_| Ok::<_, Failure>(input.take()), control, &budget,
                &physical_plan::Operator::<(), ()>::OneRow,
            ).unwrap();
            assert_eq!(matches!(counts.entries, CountIndex::Sorted(_)), target == 1);
            let mut probes = [Some(2), Some(7), None, Some(1)].into_iter();
            let mut rows = 0;
            counts.probe(
                &mut |_| Ok::<_, Failure>(probes.next().map(|key| vec![row(key)])),
                InputSlot(0), control, &mut |next| {
                    while let Some(batch) = next(NonZeroUsize::MIN)? {
                        rows += batch.len();
                    }
                    Ok(())
                },
            ).unwrap();
            assert_eq!(rows, 3);
        }
    }
}
