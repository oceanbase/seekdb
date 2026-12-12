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
//! so the three layouts can be compared with identical publication rules.
use super::*;
use std::{io::Write, os::unix::fs::MetadataExt};
use storage_io::{BlockGroup, BlockMember};

#[derive(Clone, Copy, Debug)]
enum Packing {
    Separate,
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
            Packing::Shared => file.snapshot().block_size as usize / PAGE,
            Packing::Separate => unreachable!(),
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
        Packing::Separate => {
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
                tables.push(table);
            }
            let mut out = fs::File::create(dir.0.join("current")).unwrap();
            for table in &tables {
                out.write_all(&table.reference().encode()).unwrap();
            }
            out.sync_all().unwrap();
            drop(out);
            time = start.elapsed();
            blocks = 2 * count as usize;
            written = blocks * size;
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
            blocks = entries
                .iter()
                .map(|e| e.id.index())
                .collect::<BTreeSet<_>>()
                .len();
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
                let mode =
                    [Packing::Separate, Packing::Inline, Packing::Shared][(step + round) % 3];
                measure(mode, size, 256, round);
            }
        }
    }
}

#[test]
#[ignore = "100000 small tables, up to 6.2 GiB of local space"]
fn large_population() {
    measure(Packing::Inline, SIZES[0], 100_000, 0);
    for size in SIZES {
        measure(Packing::Shared, size, 100_000, 0);
    }
}
