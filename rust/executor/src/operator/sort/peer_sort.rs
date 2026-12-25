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

//! Window peers can be observed by lag, first_value and last_value. Use the
//! PostgreSQL tuplesort radix and quicksort policies for window ordering, without
//! the arrival ordinal used by the stable sort path.
use super::{compare, BoundSortKey, Check, Error, SortRow};
use std::cmp::Ordering;

pub(super) fn sort<E: From<Error>>(
    rows: &mut [SortRow],
    keys: &[BoundSortKey<'_>],
    check: Check<'_, E>,
) -> Result<(), E> {
    let mut comparisons = 0usize;
    let mut cmp = |a: &SortRow, b: &SortRow| -> Result<Ordering, E> {
        comparisons += 1;
        if comparisons.is_multiple_of(1024) {
            check()?;
        }
        Ok(compare(a, b, keys)?)
    };
    let Some(first) = keys.first() else {
        return Ok(());
    };
    if rows.len() < RADIX_THRESHOLD
        || !matches!(
            first.declaration.oid(),
            sql_types::Oid::INT4 | sql_types::Oid::INT8
        )
    {
        return partition(rows, &mut cmp);
    }
    let read = |row: &SortRow| -> Result<Option<i64>, E> {
        let value = row.get(first.key.slot.0, first.declaration)?;
        Ok(value.as_i64().map_err(Error::from)?)
    };
    let leading =
        |row: &SortRow| -> Result<bool, E> { Ok(read(row)?.is_none() == first.key.nulls_first) };
    let mut split = 0;
    while split < rows.len() && leading(&rows[split])? {
        split += 1;
        if split.is_multiple_of(1024) {
            check()?;
        }
    }
    // Move a single gap through the unsplit tail to separate null keys.
    if split + 1 < rows.len() {
        for pos in split..rows.len() - 1 {
            if pos.is_multiple_of(1024) {
                check()?;
            }
            rows.swap(pos, split);
            rows.swap(split, pos + 1);
            split += usize::from(leading(&rows[split])?);
        }
        rows.swap(split, rows.len() - 1);
    }
    let (a, b) = rows.split_at_mut(split);
    let (nulls, values) = if first.key.nulls_first {
        (a, b)
    } else {
        (b, a)
    };
    if keys.len() > 1 {
        partition(nulls, &mut cmp)?;
    }
    if values.len() < RADIX_THRESHOLD {
        return partition(values, &mut cmp);
    }
    let key = |row: &SortRow| -> Result<u64, E> {
        let value = read(row)?.ok_or(Error::InvalidRow)?;
        let bits = if first.declaration.oid() == sql_types::Oid::INT4 {
            u64::from((value as u32) ^ (1 << 31))
        } else {
            (value as u64) ^ (1 << 63)
        };
        Ok(if first.key.descending { !bits } else { bits })
    };
    for pair in values.windows(2) {
        if cmp(&pair[0], &pair[1])?.is_gt() {
            return radix(values, 0, &key, &mut cmp, check);
        }
    }
    Ok(())
}

const RADIX_THRESHOLD: usize = 40;

// Distribute a byte in place. Each pass fills every destination bucket
// from the left. A displaced row can belong to an earlier bucket, so
// keep scanning unfinished ranges until only one bucket remains.
fn radix<E>(
    rows: &mut [SortRow],
    level: usize,
    key: &impl Fn(&SortRow) -> Result<u64, E>,
    cmp: &mut impl FnMut(&SortRow, &SortRow) -> Result<Ordering, E>,
    check: Check<'_, E>,
) -> Result<(), E> {
    let mut end = [0usize; 256];
    let byte = |row: &SortRow| -> Result<usize, E> { Ok(key(row)?.to_be_bytes()[level] as usize) };
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(1024) {
            check()?;
        }
        end[byte(row)?] += 1;
    }
    let mut cursor = [0usize; 256];
    let mut count = 0;
    let mut total = 0;
    for (bucket, size) in end.iter_mut().enumerate() {
        count += usize::from(*size != 0);
        cursor[bucket] = total;
        total += *size;
        *size = total;
    }
    while count > 1 {
        count = 0;
        for bucket in 0..256 {
            for pos in cursor[bucket]..end[bucket] {
                if pos.is_multiple_of(1024) {
                    check()?;
                }
                let dest = byte(&rows[pos])?;
                rows.swap(pos, cursor[dest]);
                cursor[dest] += 1;
            }
            count += usize::from(cursor[bucket] != end[bucket]);
        }
    }
    let mut start = 0;
    for stop in end {
        let part = &mut rows[start..stop];
        if part.len() >= RADIX_THRESHOLD && level < 7 {
            radix(part, level + 1, key, cmp, check)?;
        } else if part.len() > 1 {
            partition(part, cmp)?;
        }
        start = stop;
    }
    Ok(())
}

fn median<T, E>(
    items: &[T],
    [a, b, c]: [usize; 3],
    cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<usize, E> {
    let ab = cmp(&items[a], &items[b])?;
    let bc = cmp(&items[b], &items[c])?;
    if (ab.is_lt() && bc.is_lt()) || (!ab.is_lt() && bc.is_gt()) {
        return Ok(b);
    }
    let ac = cmp(&items[a], &items[c])?;
    Ok(if ab.is_lt() == ac.is_lt() { c } else { a })
}

fn partition<T, E>(
    mut items: &mut [T],
    cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, E>,
) -> Result<(), E> {
    loop {
        let n = items.len();
        if n < 7 {
            for i in 1..n {
                let mut j = i;
                while j > 0 && cmp(&items[j - 1], &items[j])?.is_gt() {
                    items.swap(j - 1, j);
                    j -= 1;
                }
            }
            return Ok(());
        }
        let mut sorted = true;
        for pair in items.windows(2) {
            if cmp(&pair[0], &pair[1])?.is_gt() {
                sorted = false;
                break;
            }
        }
        if sorted {
            return Ok(());
        }

        let mid = n / 2;
        let mut sample = [0, mid, n - 1];
        if n > 40 {
            let step = n / 8;
            for (slot, start) in sample.iter_mut().zip([0, mid - step, n - 1 - 2 * step]) {
                *slot = median(items, [start, start + step, start + 2 * step], cmp)?;
            }
        }
        let pivot = if n > 7 {
            median(items, sample, cmp)?
        } else {
            mid
        };
        items.swap(0, pivot);

        // Collect equal keys on both ends, then exchange them with the
        // adjacent strict partitions. All right boundaries are exclusive.
        let (mut a, mut b, mut c, mut d) = (1, 1, n, n);
        loop {
            while b < c {
                match cmp(&items[b], &items[0])? {
                    Ordering::Greater => break,
                    Ordering::Equal => {
                        items.swap(a, b);
                        a += 1;
                    }
                    Ordering::Less => {}
                }
                b += 1;
            }
            while b < c {
                match cmp(&items[c - 1], &items[0])? {
                    Ordering::Less => break,
                    Ordering::Equal => {
                        d -= 1;
                        items.swap(c - 1, d);
                    }
                    Ordering::Greater => {}
                }
                c -= 1;
            }
            if b == c {
                break;
            }
            items.swap(b, c - 1);
            b += 1;
            c -= 1;
        }
        let left_len = b - a;
        let right_len = d - c;
        let low = a.min(left_len);
        for i in 0..low {
            items.swap(i, b - low + i);
        }
        let high = (n - d).min(right_len);
        for i in 0..high {
            items.swap(b + i, n - high + i);
        }

        // Only recurse into the smaller half to bound stack consumption.
        let (prefix, right) = items.split_at_mut(n - right_len);
        let left = &mut prefix[..left_len];
        let (small, large) = if left_len <= right_len {
            (left, right)
        } else {
            (right, left)
        };
        partition(small, cmp)?;
        items = large;
    }
}
