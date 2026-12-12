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

//! One-row SSTables only. Keep the durable directory separate from the data
//! to isolate allocation. Only the two page layouts share publication rules.
use super::*;
use std::{io::Write, os::unix::fs::MetadataExt};
use storage_io::{BlockGroup, BlockMember};

#[derive(Clone, Copy, Debug)]
enum Packing {
    Native,
    Inline,
    Shared,
}

#[derive(Clone)]
struct Entry {
    id: BlockId,
    offset: usize,
    // One allocation hold per backing block, cloned by every resident slice.
    _hold: BlockGroup,
}

// The experiment uses one independently checksummed, aligned page per table.
// The page holds the tablet identity, version, and the complete indexed macro.
fn page(tablet: u64, version: u64) -> Vec<u8> {
    let mut key = row_prefix(TabletId(tablet), b"k");
    key.extend_from_slice(&(!version).to_be_bytes());
    let mut flat = index_writer(3, PAGE).unwrap();
    let value = (tablet ^ version).to_be_bytes();
    assert!(append_index(
        &mut flat,
        &[
            FlatDatum::RawBytes(&key),
            FlatDatum::RawBytes(&[0]),
            FlatDatum::RawBytes(&value)
        ],
        PAGE
    )
    .unwrap());
    let mut mac = macro_block::Writer::new(PAGE - 32).unwrap();
    assert!(mac.append(&finish_index(&mut flat).unwrap()).unwrap());
    let bytes = mac.finish().unwrap().unwrap();
    let mut out = Vec::with_capacity(PAGE);
    for field in [tablet, version, bytes.len() as u64] {
        out.extend(field.to_le_bytes());
    }
    out.extend(bytes);
    out.resize(PAGE - 8, 0);
    out.extend(crc32c(0, &out).to_le_bytes());
    out
}

fn number(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

impl Entry {
    fn version(&self, file: &BlockFile, tablet: u64) -> u64 {
        let data = read(file, self.id, self.offset, PAGE);
        assert_eq!(crc32c(0, &data[..PAGE - 8]), number(&data[PAGE - 8..]));
        assert_eq!(number(&data), tablet);
        let version = number(&data[8..]);
        let block = macro_block::Block::open(&data[24..24 + number(&data[16..]) as usize]).unwrap();
        let mut scratch = Vec::new();
        let micro = block.microblock(0, &mut scratch).unwrap();
        assert_eq!(micro.row_count(), 1);
        let mut key = row_prefix(TabletId(tablet), b"k");
        key.extend_from_slice(&(!version).to_be_bytes());
        assert_eq!(micro.cell(0, 0).unwrap().bytes().unwrap(), key);
        assert_eq!(
            micro.cell(0, 2).unwrap().bytes().unwrap(),
            (tablet ^ version).to_be_bytes()
        );
        version
    }
}

struct Appender<'a> {
    file: &'a BlockFile,
    slots: usize,
    current: Option<Entry>,
}

impl<'a> Appender<'a> {
    fn new(file: &'a BlockFile, mode: Packing) -> Self {
        let slots = match mode {
            Packing::Inline => 1,
            Packing::Shared => file.block_size() as usize / PAGE,
            Packing::Native => unreachable!(),
        };
        Self {
            file,
            slots,
            current: None,
        }
    }

    fn push(&mut self, tablet: u64, version: u64) -> Entry {
        if self.current.is_none() {
            let (id, hold) = self
                .file
                .allocate_owned(GROWTH, SpaceBudget::default())
                .unwrap();
            self.current = Some(Entry {
                id,
                offset: 0,
                _hold: hold,
            });
        }
        let entry = self.current.take().unwrap();
        let start = entry.offset as u64;
        let end = start + PAGE as u64;
        let tx = self
            .file
            .region(entry.id, start..end)
            .unwrap()
            .write_at(&page(tablet, version), 0);
        tx.result.unwrap();
        assert_eq!(tx.bytes, PAGE);
        if (end as usize) < self.slots * PAGE {
            self.current = Some(Entry {
                offset: end as usize,
                ..entry.clone()
            });
        }
        entry
    }
}

fn publish(dir: &Path, file: &BlockFile, entries: &[Entry]) {
    file.sync().unwrap();
    let mut bytes = Vec::new();
    for entry in entries {
        for field in [entry.id.index(), entry.id.generation(), entry.offset as u64] {
            bytes.extend(field.to_le_bytes());
        }
    }
    bytes.extend(crc32c(0, &bytes).to_le_bytes());
    let tmp = dir.join("next");
    let mut out = fs::File::create(&tmp).unwrap();
    out.write_all(&bytes).unwrap();
    out.sync_all().unwrap();
    drop(out);
    file_io::publish_file(&tmp, &dir.join("current")).unwrap();
    file_io::sync_directory(dir).unwrap();
}

fn reopen(dir: &Path, size: usize) -> (BlockFile, Vec<Entry>) {
    let data = fs::read(dir.join("current")).unwrap();
    let (body, crc) = data.split_at(data.len() - 8);
    assert_eq!(crc32c(0, body), number(crc));
    assert_eq!(body.len() % 24, 0);
    let mut file = UnmarkedBlockFile::open_existing(&dir.join("data"), config(size)).unwrap();
    let mut holds = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for item in body.chunks_exact(24) {
        let id = BlockId::new(number(item), number(&item[8..])).unwrap();
        let offset = number(&item[16..]) as usize;
        assert!(offset < size && offset % PAGE == 0 && seen.insert((id.index(), offset)));
        let hold = holds
            .entry((id.index(), id.generation()))
            .or_insert_with(|| {
                file.recover(&[BlockMember {
                    id,
                    kind: BlockKind::Metadata,
                }])
                .unwrap()
            });
        entries.push(Entry {
            id,
            offset,
            _hold: hold.clone(),
        });
    }
    (file.finish_marking().unwrap(), entries)
}

fn measure(mode: Packing, size: usize, count: u64, round: usize) {
    let dir = Directory::new("tiny");
    let path = dir.0.join("data");
    let file = create(&path, size);
    let start = Instant::now();
    let blocks;
    let written;
    let time;
    let verify;
    match mode {
        Packing::Native => {
            let mut tables = Vec::new();
            for id in 1..=count {
                let w = Writer::new_spanning(&file, TabletId(id), GROWTH, SpaceBudget::default())
                    .unwrap();
                let mut w = RowWriter::new(w, PAGE).unwrap();
                w.append(&PhysicalRow {
                    key: b"k".to_vec(),
                    version: 1,
                    data: transaction::FrozenTabletData::Value(
                        (id ^ 1).to_be_bytes().as_slice().into(),
                    ),
                })
                .unwrap();
                let table = w.finish().unwrap().unwrap();
                assert_eq!(table.macroblock_count(), 1);
                assert!(table.macros[0].inline.is_some());
                tables.push(table);
            }
            let mut out = fs::File::create(dir.0.join("current")).unwrap();
            for table in &tables {
                out.write_all(&table.reference().encode()).unwrap();
            }
            out.sync_all().unwrap();
            drop(out);
            time = start.elapsed();
            blocks = tables.len();
            written = tables
                .iter()
                .map(|table| table.reference().first.allocated_bytes(size as u64) as usize)
                .sum::<usize>();
            drop(tables);
            drop(file);
            let start = Instant::now();
            let mut file = UnmarkedBlockFile::open_existing(&path, config(size)).unwrap();
            let data = fs::read(dir.0.join("current")).unwrap();
            let tables: Vec<_> = data
                .chunks_exact(24)
                .enumerate()
                .map(|(i, r)| {
                    Sstable::recover(
                        &mut file,
                        TabletId(i as u64 + 1),
                        BlockObjectRef::decode(r).unwrap(),
                    )
                    .unwrap()
                })
                .collect();
            let _file = file.finish_marking().unwrap();
            assert_eq!(tables.len(), count as usize);
            for t in tables {
                let mut rows = t.rows(
                    (std::ops::Bound::Unbounded, std::ops::Bound::Unbounded),
                    false,
                );
                let row = rows.next().unwrap().unwrap();
                assert_eq!(row.data.payload(), (t.tablet().0 ^ 1).to_be_bytes());
                assert!(rows.next().is_none());
            }
            verify = start.elapsed();
        }
        _ => {
            let mut writer = Appender::new(&file, mode);
            let entries: Vec<_> = (1..=count)
                .map(|id| {
                    let entry = writer.push(id, 1);
                    file.sync().unwrap();
                    entry
                })
                .collect();
            drop(writer);
            publish(&dir.0, &file, &entries);
            time = start.elapsed();
            blocks = backing_blocks(&entries);
            written = count as usize * PAGE;
            drop(entries);
            drop(file);
            let start = Instant::now();
            let (file, entries) = reopen(&dir.0, size);
            assert_eq!(entries.len(), count as usize);
            for (index, e) in entries.iter().enumerate() {
                assert_eq!(e.version(&file, index as u64 + 1), 1);
            }
            verify = start.elapsed();
        }
    }
    let allocated = path.metadata().unwrap().blocks() * 512;
    println!(
        "tiny,{mode:?},{size},{round},{count},{blocks},{allocated},{written},{},{}",
        time.as_micros(),
        verify.as_micros()
    );
}

#[test]
#[ignore = "release benchmark on a local Linux filesystem"]
fn compare_tiny() {
    for size in SIZES {
        for round in 0..5 {
            for step in 0..3 {
                let mode = [Packing::Native, Packing::Inline, Packing::Shared][(step + round) % 3];
                measure(mode, size, 256, round);
            }
        }
    }
}

#[test]
#[ignore = "100000 small tables, up to 6.2 GiB of local space"]
fn large_population() {
    measure(Packing::Inline, SIZES[0], 100_000, 0);
    for size in &SIZES[1..] {
        measure(Packing::Shared, *size, 100_000, 0);
    }
}

// Separate filters let the harness compare process high-water marks without
// retaining allocations from a preceding layout.
#[test]
#[ignore = "100000 shared pages on a local Linux filesystem"]
fn shared_page_file() {
    measure(Packing::Shared, SIZES[0], 100_000, 0);
}

fn backing_blocks(entries: &[Entry]) -> usize {
    entries
        .iter()
        .map(|e| e.id.index())
        .collect::<BTreeSet<_>>()
        .len()
}

// Select the most recent of four one-row runs for each tablet. The merge
// reads every input page, including the superseded versions. A reader holds
// the previous generation until the replacement has been verified.
#[test]
#[ignore = "local flush, merge and retirement load"]
fn churn() {
    const N: usize = 2048;
    for size in [PAGE].into_iter().chain(SIZES) {
        for round in 0..5 {
            for i in 0..2 {
                let mode = [Packing::Inline, Packing::Shared][(round + i) % 2];
                if size == PAGE && matches!(mode, Packing::Shared) {
                    continue;
                }
                let dir = Directory::new("churn");
                let file = create(&dir.0.join("data"), size);
                let initial = stat("wchar:");
                let start = Instant::now();
                let mut runs = Vec::new();
                for version in 1..=4 {
                    let mut writer = Appender::new(&file, mode);
                    for id in 1..=N {
                        runs.push(writer.push(id as u64, version));
                    }
                    publish(&dir.0, &file, &runs);
                }
                let flush = start.elapsed();
                let before_merge = stat("wchar:");
                let merge = Instant::now();
                let mut writer = Appender::new(&file, mode);
                let merged: Vec<_> = (0..N)
                    .map(|i| {
                        let id = i as u64 + 1;
                        let version = runs
                            .iter()
                            .skip(i)
                            .step_by(N)
                            .map(|e| e.version(&file, id))
                            .max()
                            .unwrap();
                        writer.push(id, version)
                    })
                    .collect();
                drop(writer);
                publish(&dir.0, &file, &merged);
                let merge = merge.elapsed();
                let after_merge = stat("wchar:");
                let pinned = backing_blocks(&runs) + backing_blocks(&merged);
                assert_eq!(runs[0].version(&file, 1), 1);
                let old = runs[0].id;
                drop(runs);
                assert!(file.region(old, 0..1).is_err());
                for (i, e) in merged.iter().enumerate() {
                    assert_eq!(e.version(&file, i as u64 + 1), 4);
                }

                // Keep one tablet in four, retire the rest. Retain the old
                // root until its replacement directory has reached disk.
                let survivors: Vec<_> = merged.iter().step_by(4).cloned().collect();
                publish(&dir.0, &file, &survivors);
                drop(merged);
                let fragmented = backing_blocks(&survivors);
                let start = Instant::now();
                let mut output = Appender::new(&file, mode);
                let mut packed = Vec::new();
                let mut moved = 0;
                for (i, e) in survivors.iter().enumerate() {
                    let id = (i * 4 + 1) as u64;
                    if fragmented > survivors.len().div_ceil(output.slots) {
                        packed.push(output.push(id, e.version(&file, id)));
                        moved += PAGE;
                    } else {
                        packed.push(e.clone());
                    }
                }
                publish(&dir.0, &file, &packed);
                let packing = start.elapsed();
                drop(output);
                drop(survivors);
                let compacted = backing_blocks(&packed);
                // Recreate the retired population under different identities.
                let mut writer = Appender::new(&file, mode);
                for i in packed.len()..N {
                    packed.push(writer.push((N + i) as u64, 5));
                }
                drop(writer);
                publish(&dir.0, &file, &packed);
                drop(packed);
                drop(file);
                let (file, live) = reopen(&dir.0, size);
                assert_eq!(live.len(), N);
                for (i, e) in live.iter().enumerate() {
                    let (id, version) = if i < N / 4 {
                        (i * 4 + 1, 4)
                    } else {
                        (N + i, 5)
                    };
                    assert_eq!(e.version(&file, id as u64), version);
                }
                println!("churn,{mode:?},{size},{round},{},{},{},{},{pinned},{fragmented},{compacted},{moved},{}",flush.as_micros(),merge.as_micros(),before_merge-initial,after_merge-before_merge,packing.as_micros());
            }
        }
    }
}

#[test]
fn interrupted_replacement() {
    const CASE: &str = "SSTABLE_PROBE_REPLACEMENT";
    const COUNT: u64 = 65;
    if let Some(dir) = std::env::var_os(CASE) {
        let dir = PathBuf::from(dir);
        let file = create(&dir.join("data"), SIZES[0]);
        let mut writer = Appender::new(&file, Packing::Shared);
        let old: Vec<_> = (1..=COUNT).map(|i| writer.push(i, 1)).collect();
        publish(&dir, &file, &old);
        let replacement: Vec<_> = (1..=COUNT)
            .filter(|i| i % 2 == 0)
            .map(|i| writer.push(i, 2))
            .collect();
        file.sync().unwrap();
        if dir.join("install").exists() {
            publish(&dir, &file, &replacement);
        }
        std::process::exit(42);
    }
    for installed in [false, true] {
        let dir = Directory::new("cut");
        if installed {
            fs::write(dir.0.join("install"), []).unwrap();
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "layout_probe::small::interrupted_replacement"])
            .env(CASE, &dir.0)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(42));
        for _ in 0..2 {
            let (file, selected) = reopen(&dir.0, SIZES[0]);
            let stride = if installed { 2 } else { 1 };
            assert_eq!(selected.len() as u64, COUNT / stride);
            // Force reuse of blocks outside the published set before reading it.
            let mut writer = Appender::new(&file, Packing::Shared);
            let pressure: Vec<_> = (1..=COUNT * 2).map(|i| writer.push(COUNT + i, 3)).collect();
            for (index, e) in selected.iter().enumerate() {
                assert_eq!(e.version(&file, (index as u64 + 1) * stride), stride);
            }
            drop(pressure);
        }
    }
}

/// Isolate the benefit of allocating at page granularity from the benefit
/// of sharing. Only the small-table file uses this geometry.
#[test]
#[ignore = "100000 single-page objects on a local Linux filesystem"]
fn page_sized_file() {
    measure(Packing::Inline, PAGE, 100_000, 0);
}
