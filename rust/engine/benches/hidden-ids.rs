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

//! Compare per-tablet and leased row ID allocation, including synchronous WAL writes.

use engine::{DatabaseStore, Isolation, StorageDirectory, METADATA_TABLET};
use kv::KVStore;
use std::{hint::black_box, num::NonZeroU64, time::Instant};
use storage_row::StatementWrite;
use tempfile::tempdir;

fn main() {
    const CALLS: u64 = 512;
    for width in [1, 256] {
        let count = NonZeroU64::new(width).unwrap();
        let mut baseline = None;
        for exact in [true, false] {
            let dir = tempdir().unwrap();
            let directory = StorageDirectory::open(dir.path(), true).unwrap();
            let metadata = KVStore::open(dir.path().join("kv")).unwrap();
            let db = DatabaseStore::open_rows(directory, kv_api::Store::new(metadata)).unwrap();
            let create = db.begin(Isolation::ReadCommitted, false).unwrap();
            let id = db.stage_create_tablet(&create).unwrap().id();
            db.commit(&create).unwrap();

            let tx = db.begin(Isolation::ReadCommitted, false).unwrap();
            let stmt = db.begin_statement(&tx).unwrap();
            let writer = db.statement_writes(&tx, &stmt);
            let start = db.current_wal_lsn().unwrap();
            let now = Instant::now();
            let mut consumed = 0;
            for _ in 0..CALLS {
                let batch = if exact {
                    db.reserve_row_ids(&tx, id, count, None).unwrap()
                } else {
                    writer.reserve_row_ids(METADATA_TABLET, count).unwrap()
                };
                let batch = black_box(batch);
                consumed += batch.end - batch.start;
            }
            let elapsed = now.elapsed();
            let wal = db.current_wal_lsn().unwrap() - start;
            assert_eq!(consumed, CALLS * width);
            let mode = if exact { "tablet" } else { "leased" };
            eprintln!(
                "{mode} {CALLS}x{width} {:.1} ns/call {:.1} ns/id {wal} WAL bytes",
                elapsed.as_nanos() as f64 / CALLS as f64,
                elapsed.as_nanos() as f64 / consumed as f64
            );
            if exact {
                baseline = Some(wal);
            } else {
                assert!(wal > 0 && wal < baseline.unwrap());
            }
            db.end_statement(&tx, &stmt, false).unwrap();
            db.abort(&tx).unwrap();
        }
    }
}
