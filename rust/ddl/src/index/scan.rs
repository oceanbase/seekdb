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

use row_store::{IndexEncoding, IndexTarget, KeyPart, RowCodec};
use storage_row::{IndexRows, ScannedRow};

/// The session holds its instance-wide reservation until the operation returns.
pub trait MaintenanceWorkers {
    fn with_workers(&self, requested: usize, operation: &mut dyn FnMut(usize));
}

pub(crate) struct ParallelIndex<'a> {
    workers: &'a dyn MaintenanceWorkers,
    target: &'a IndexTarget,
    codec: &'a RowCodec,
}

impl<'a> ParallelIndex<'a> {
    pub(super) fn new(
        workers: Option<&'a dyn MaintenanceWorkers>,
        access: catalog::IndexAccess,
        target: &'a IndexTarget,
        codec: &'a RowCodec,
    ) -> Option<Self> {
        // Keep expressions, predicates and their notices on the session thread.
        let workers = workers?;
        (access == catalog::IndexAccess::Btree
            && matches!(
                target.encoding,
                IndexEncoding::Signed | IndexEncoding::Tuple
            )
            && target.predicate.is_none()
            && target
                .parts
                .iter()
                .all(|part| matches!(part, KeyPart::Column(..) | KeyPart::Included(_))))
        .then_some(Self {
            workers,
            target,
            codec,
        })
    }
}

impl catalog_storage::IndexScan for ParallelIndex<'_> {
    fn scan(
        &self,
        rows: impl Iterator<Item = error::Result<ScannedRow>>,
        insert: impl FnMut(&[u8], &[u8], IndexRows) -> error::Result<()>,
    ) -> error::Result<()> {
        let Self {
            workers,
            target,
            codec,
        } = *self;
        scan_rows(
            workers,
            rows,
            |primary, row| Ok(target.backfill(codec, primary, row)?),
            insert,
        )
    }
}

// Bound both the scanned bytes and the retained keys, which can expand when
// decoding compressed values. The leader processes one chunk of each batch.
const CHUNK_ROWS: usize = 1024;
const BATCH_ROWS: usize = 8 * CHUNK_ROWS;
const BATCH_BYTES: usize = 4 * 1024 * 1024;

fn scan_rows(
    workers: &dyn MaintenanceWorkers,
    rows: impl Iterator<Item = error::Result<ScannedRow>>,
    project: impl Fn(&[u8], &[u8]) -> error::Result<IndexRows> + Sync,
    mut insert: impl FnMut(&[u8], &[u8], IndexRows) -> error::Result<()>,
) -> error::Result<()> {
    let mut batch = Vec::new();
    let mut bytes = 0;
    let mut prepared = Vec::new();
    let mut flush = |batch: &mut Vec<ScannedRow>| -> error::Result<()> {
        prepared.clear();
        let requested = (batch.len() / CHUNK_ROWS).saturating_sub(1);
        if requested != 0 {
            workers.with_workers(requested, &mut |count| {
                if count != 0 {
                    prepared.resize_with(batch.len(), || None);
                    prepare(batch, &mut prepared, count, &project);
                }
            });
        }
        // Deliver errors in scan order, including conflicts from earlier writes.
        // Missing slots cover serial batches, wide keys and failed thread starts.
        for (i, (primary, row)) in batch.drain(..).enumerate() {
            let entries = prepared
                .get_mut(i)
                .and_then(Option::take)
                .unwrap_or_else(|| project(&primary, &row))?;
            insert(&primary, &row, entries)?;
        }
        Ok(())
    };
    for row in rows {
        let (primary, value) = match row {
            Ok(pair) => pair,
            Err(error) => {
                flush(&mut batch)?;
                return Err(error);
            }
        };
        let size = primary.capacity() + value.len();
        if !batch.is_empty() && bytes + size > BATCH_BYTES {
            flush(&mut batch)?;
            bytes = 0;
        }
        bytes += size;
        batch.push((primary, value));
        // Process oversized rows on their own before reading another row.
        if bytes >= BATCH_BYTES || batch.len() == BATCH_ROWS {
            flush(&mut batch)?;
            bytes = 0;
        }
    }
    flush(&mut batch)
}

fn prepare(
    rows: &[ScannedRow],
    output: &mut [Option<error::Result<IndexRows>>],
    workers: usize,
    project: &(impl Fn(&[u8], &[u8]) -> error::Result<IndexRows> + Sync),
) {
    let width = rows.len().div_ceil(workers + 1);
    let fill = |rows: &[ScannedRow], output: &mut [Option<error::Result<IndexRows>>]| {
        let mut remaining = BATCH_BYTES / (workers + 1);
        for ((primary, row), slot) in rows.iter().zip(output) {
            let result = project(primary, row);
            if let Ok(entries) = &result {
                let bytes = entries
                    .iter()
                    .map(|entry| {
                        entry.key.capacity() + entry.value.as_ref().map_or(0, Vec::capacity)
                    })
                    .sum::<usize>();
                if bytes > remaining {
                    break;
                }
                remaining -= bytes;
            }
            *slot = Some(result);
        }
    };
    std::thread::scope(|scope| {
        let mut chunks = rows.chunks(width).zip(output.chunks_mut(width));
        let Some((first, slots)) = chunks.next() else {
            return;
        };
        let fill = &fill;
        for (rows, output) in chunks {
            if std::thread::Builder::new()
                .name("sql-index".into())
                .spawn_scoped(scope, move || fill(rows, output))
                .is_err()
            {
                break;
            }
        }
        fill(first, slots);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};
    use std::thread;

    struct Workers {
        limit: usize,
        active: Cell<usize>,
    }

    impl MaintenanceWorkers for Workers {
        fn with_workers(&self, requested: usize, operation: &mut dyn FnMut(usize)) {
            self.active.set(requested.min(self.limit));
            operation(self.active.get());
            self.active.set(0);
        }
    }

    fn input(count: usize) -> impl Iterator<Item = error::Result<ScannedRow>> {
        (0..count).map(|n| Ok((n.to_be_bytes().to_vec(), Arc::default())))
    }

    #[test]
    fn only_large_scans_with_available_slots_prepare_keys_off_thread() {
        let leader = thread::current().id();
        for (rows, limit, expected) in [(7, 2, 0), (4096, 0, 0), (4096, 1, 1), (4096, 2, 2)] {
            let workers = Workers {
                limit,
                active: Cell::new(0),
            };
            let threads = Mutex::new(std::collections::HashSet::new());
            let mut seen = 0usize;
            scan_rows(
                &workers,
                input(rows),
                |primary, _| {
                    let thread = thread::current().id();
                    if thread != leader {
                        threads.lock().unwrap().insert(thread);
                    }
                    Ok([storage_row::IndexRow {
                        key: primary.to_vec(),
                        value: None,
                    }]
                    .into_iter()
                    .collect())
                },
                |primary, _, entries| {
                    assert_eq!(thread::current().id(), leader);
                    assert_eq!(workers.active.get(), 0);
                    assert_eq!(primary, seen.to_be_bytes());
                    assert_eq!(entries[0].key, primary);
                    seen += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(seen, rows);
            assert_eq!(threads.into_inner().unwrap().len(), expected);
        }
    }

    #[test]
    fn earlier_insert_and_projection_errors_precede_a_later_scan_failure() {
        let workers = Workers {
            limit: 2,
            active: Cell::new(0),
        };
        for (duplicate, expected, written) in [(true, "duplicate", 3), (false, "invalid key", 3000)]
        {
            let mut seen = 0;
            let rows = input(4096).chain([Err(std::io::Error::other("scan").into())]);
            let error = scan_rows(
                &workers,
                rows,
                |primary, _| {
                    if primary == 3000usize.to_be_bytes() {
                        return Err(std::io::Error::other("invalid key").into());
                    }
                    Ok(IndexRows::new())
                },
                |_, _, _| {
                    if duplicate && seen == 3 {
                        return Err(std::io::Error::other("duplicate").into());
                    }
                    seen += 1;
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected);
            assert_eq!(seen, written);
            assert_eq!(workers.active.get(), 0);
        }
    }
}
