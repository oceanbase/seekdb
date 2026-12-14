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

//! Linux-only storage experiments. Each invocation owns a fresh temporary directory.
use super::*;
use checksum::crc32c;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use storage_io::{BlockConfig, FileSize};

mod reads;
mod small;

const PAGE: usize = 4096;
const SIZES: [usize; 3] = [64 << 10, 256 << 10, 2 << 20];
const GROWTH: GrowthPolicy = GrowthPolicy {
    max_bytes: 1 << 40,
    next_bytes: 32 << 20,
};

struct Directory(PathBuf);

impl Directory {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("layout-{}-{label}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn config(size: usize) -> BlockConfig {
    BlockConfig {
        block_size: size as u64,
        initial_size: FileSize::Bytes((size * 2) as u64),
        direct_io: false,
        punch_holes: false,
    }
}

fn create(path: &Path, size: usize) -> BlockFile {
    UnmarkedBlockFile::open(
        path,
        config(size),
        SpaceBudget::default(),
        file_io::DirectoryDurability::Required,
        &mut Default::default(),
    )
    .unwrap()
    .finish_marking()
    .unwrap()
}

fn read(file: &BlockFile, id: BlockId, start: usize, len: usize) -> Vec<u8> {
    let mut buf = vec![0; len];
    let result = file
        .region(id, start as u64..(start + len) as u64)
        .unwrap()
        .read_at(&mut buf, 0);
    result.result.unwrap();
    assert_eq!(result.bytes, len);
    buf
}

fn stat(key: &str) -> u64 {
    let data = fs::read_to_string("/proc/self/io").unwrap();
    data.lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn single_row_root_reopens_in_one_page() {
    let dir = Directory::new("inline");
    let path = dir.0.join("data");
    let tablet = TabletId(23);
    let reference = {
        let file = create(&path, SIZES[0]);
        let before = file.snapshot().free_blocks;
        let writer = Writer::new_spanning(&file, tablet, GROWTH, SpaceBudget::default()).unwrap();
        let mut rows = RowWriter::new(writer, PAGE).unwrap();
        rows.append(&PhysicalRow {
            key: b"k".to_vec(),
            version: 12,
            data: transaction::FrozenTabletData::Value(b"abc".as_slice().into()),
        })
        .unwrap();
        let table = rows.finish().unwrap().unwrap();
        assert_eq!(before - file.snapshot().free_blocks, 1);
        table.reference()
    };
    let mut file = UnmarkedBlockFile::open_existing(&path, config(SIZES[0])).unwrap();
    let table = Sstable::recover(&mut file, tablet, reference).unwrap();
    let _file = file.finish_marking().unwrap();
    let row = table
        .rows((std::ops::Bound::Unbounded, std::ops::Bound::Unbounded), false)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(row.key, b"k");
    assert_eq!(row.version, 12);
}
