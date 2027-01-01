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

//! Measure filtered physical scans with and without projected data.
//! Keep block creation outside the timing interval. Validate every returned
//! key and projected image across microblock boundaries.
use std::ops::Bound::Unbounded;
use std::sync::Arc;
use std::time::Instant;
use storage::io::{BlockConfig, FileSize, GrowthPolicy, SpaceBudget, UnmarkedBlockFile};
use storage::sstable::{Projection, RowWriter, VersionRows, Writer};
use storage_row::{Column, Encoder, FrozenTabletData, Layout, StorageType, TabletId};

const ROWS: usize = 16_384;
const PASSES: usize = 32;

fn thread_cpu_ns() -> Option<u64> {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let file = UnmarkedBlockFile::open(
        &dir.path().join("blocks"),
        BlockConfig {
            block_size: 16384,
            initial_size: FileSize::Bytes(32768),
            direct_io: false,
            punch_holes: false,
        },
        SpaceBudget::default(),
        file_io::DirectoryDurability::Required,
        &mut Default::default(),
    )
    .unwrap()
    .finish_marking()
    .unwrap();
    let growth = GrowthPolicy {
        max_bytes: 64 << 20,
        next_bytes: 1 << 20,
    };
    let writer = Writer::new_spanning(&file, TabletId(4), growth, SpaceBudget::default()).unwrap();
    let columns = (16..=17)
        .map(|id| Column {
            id,
            storage_type: StorageType::Bytes,
            nullable: false,
            added: 0,
            dropped: None,
            missing: None,
        })
        .collect();
    let layout = Layout::new(0, columns).unwrap();
    let writer = RowWriter::new(writer, 4096)
        .unwrap()
        .with_layout(Some(Arc::new(layout)))
        .unwrap();
    let input = (0..ROWS as u64)
        .map(|n| {
            let key = (n ^ 1 << 63).to_be_bytes();
            let mut enc = Encoder::with_capacity(192);
            let value = format!("prefix-{n:08}-{}-{}", "w".repeat(94), n % 4);
            enc.push(17, Some(value.as_bytes())).unwrap();
            (key, enc.finish_image(0).unwrap())
        })
        .collect::<Vec<_>>();
    let refs = input
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect::<Vec<_>>();
    let table = writer.finish_run(7, &refs).unwrap().unwrap();

    for _ in 0..4 {
        for keys_only in [true, false] {
            let start = Instant::now();
            let cpu = thread_cpu_ns();
            let mut count = 0;
            for _ in 0..PASSES {
                let projection = if keys_only {
                    Projection::Keys
                } else {
                    Projection::Columns(Arc::from([17]))
                };
                let rows = VersionRows::new(&table, (Unbounded, Unbounded), false, projection)
                    .with_candidates(Some(Arc::new(|key| key[7] & 3 == 3)));
                for (i, row) in rows.enumerate() {
                    let row = row.unwrap();
                    let (key, expected) = &input[4 * i + 3];
                    assert_eq!(&row.key, key);
                    let FrozenTabletData::Value(value) = row.data else {
                        panic!("expected a live row")
                    };
                    if !keys_only {
                        assert_eq!(&*value, expected);
                    }
                    count += 1;
                }
            }
            let cpu = cpu.and_then(|start| thread_cpu_ns()?.checked_sub(start));
            assert_eq!(count, PASSES * ROWS / 4);
            let elapsed = start.elapsed().as_nanos();
            let cpu = cpu.map_or_else(|| "unavailable".to_owned(), |ns| ns.to_string());
            println!("keys_only={keys_only} hits={count} thread_cpu_ns={cpu} elapsed_ns={elapsed}");
        }
    }
}
