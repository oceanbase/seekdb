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

use super::*;
use std::os::fd::AsRawFd;

const TABLET: TabletId = TabletId(42);
const COUNT: u64 = 32768;
// Physical prefix of one BLKOBJ03 fragment. Verify it against the real
// BlockObject during index construction before trusting any slices.
const PREFIX: usize = 48;

fn payload(mut n: u64) -> [u8; 512] {
    let mut bytes = [0; 512];
    n += 1;
    for part in bytes.chunks_exact_mut(8) {
        n ^= n << 13;
        n ^= n >> 7;
        n ^= n << 17;
        part.copy_from_slice(&n.to_le_bytes());
    }
    bytes
}

fn make_file(path: &Path, size: usize) -> (BlockFile, Sstable) {
    let reference = {
        let file = create(path, size);
        let writer = Writer::new_spanning(&file, TABLET, GROWTH, SpaceBudget::default()).unwrap();
        let mut writer = RowWriter::new(writer, PAGE).unwrap();
        for n in 0..COUNT {
            writer
                .append(&PhysicalRow {
                    key: n.to_be_bytes().to_vec(),
                    version: 1,
                    data: transaction::FrozenTabletData::Value(payload(n).as_slice().into()),
                })
                .unwrap();
        }
        writer.finish().unwrap().unwrap().reference()
    };
    let mut file = UnmarkedBlockFile::open_existing(path, config(size)).unwrap();
    let table = Sstable::recover(&mut file, TABLET, reference).unwrap();
    (file.finish_marking().unwrap(), table)
}

struct Child {
    end: Vec<u8>,
    id: BlockId,
    start: usize,
    len: usize,
    crc: u64,
}

impl Child {
    fn span(&self) -> (usize, usize) {
        let start = self.start / PAGE * PAGE;
        (start, (self.start + self.len).next_multiple_of(PAGE) - start)
    }
    fn fetch(&self, file: &BlockFile) -> Result<Vec<u8>> {
        let (start, len) = self.span();
        let buf = read(file, self.id, start, len);
        let at = self.start - start;
        if crc32c(0, &buf[at..at + self.len]) != self.crc {
            return Err(micro_block::Error::ChecksumMismatch.into());
        }
        Ok(buf)
    }
    fn visit(&self, file: &BlockFile, mut visit: impl FnMut(&Micro<'_>)) {
        let buf = self.fetch(file).unwrap();
        let at = self.start % PAGE;
        let mut scratch = Vec::new();
        visit(&Micro::open(&buf[at..at + self.len], &mut scratch, None).unwrap());
    }
}

// Construct the side index only from complete, verified blocks after recovery.
fn children(file: &BlockFile, table: &Sstable) -> Vec<Child> {
    let mut children = Vec::new();
    for i in 0..table.macroblock_count() {
        let mut pin = None;
        let (_, m) = table.macros.entry(i, &mut pin).unwrap();
        let bytes = table.read_macroblock(i).unwrap();
        let block = bytes.open().unwrap();
        let id = m.object.reference().first;
        assert_eq!(read(file, id, PREFIX, bytes.0.len()), bytes.0);
        for j in 0..block.microblock_count() {
            let (start, end) = block.child_range(j).unwrap();
            let mut scratch = Vec::new();
            let micro = block.projected(j, &mut scratch, Some(&[0])).unwrap();
            let key = micro.cell(micro.row_count() - 1, 0).unwrap().bytes().unwrap();
            children.push(Child {
                end: key.to_vec(),
                id,
                start: start + PREFIX,
                len: end - start,
                crc: crc32c(0, &bytes.0[start..end]),
            });
        }
    }
    children.shrink_to_fit();
    children
}

fn check(micro: &Micro<'_>, key: &[u8], n: u64) {
    let row = (0..micro.row_count())
        .find(|&i| micro.cell(i, 0).unwrap().bytes().unwrap() == key)
        .unwrap();
    assert_eq!(micro.cell(row, 2).unwrap().bytes().unwrap(), payload(n));
}

fn scan(file: &BlockFile, table: &Sstable, index: &[Child], partial: bool) -> usize {
    let mut count = 0;
    let mut bytes = 0;
    let mut check = |micro: &Micro<'_>| {
        for i in 0..micro.row_count() {
            assert_eq!(micro.cell(i, 2).unwrap().bytes().unwrap(), payload(count));
            count += 1;
        }
    };
    if partial {
        for child in index {
            child.visit(file, &mut check);
            bytes += child.span().1;
        }
    } else {
        for i in 0..table.macroblock_count() {
            let buf = table.read_macroblock(i).unwrap();
            let block = buf.open().unwrap();
            let mut scratch = Vec::new();
            for j in 0..block.microblock_count() {
                check(&block.microblock(j, &mut scratch).unwrap());
            }
            bytes += table
                .macros
                .entry(i, &mut None)
                .unwrap()
                .1
                .object
                .reference()
                .first
                .allocated_bytes(file.block_size()) as usize;
        }
    }
    assert_eq!(count, COUNT);
    bytes
}

#[test]
#[ignore = "release benchmark on a local Linux filesystem"]
fn compare_reads() {
    let dir = Directory::new("reads");
    for size in SIZES {
        let path = dir.0.join(size.to_string());
        let (file, table) = make_file(&path, size);
        let begin = Instant::now();
        let index = children(&file, &table);
        let extra = index.capacity() * std::mem::size_of::<Child>()
            + index.iter().map(|c| c.end.capacity()).sum::<usize>();
        println!(
            "index,{size},{},{extra},{}",
            index.len(),
            begin.elapsed().as_micros()
        );
        let fd = fs::File::open(&path).unwrap();
        for repeat in 0..5 {
            for cold in [false, true] {
                for partial in [repeat % 2 == 0, repeat % 2 != 0] {
                    let mut latency = Vec::new();
                    let mut bytes = 0;
                    let mut physical = 0;
                    let mut misses = 0;
                    let requests = if cold { 32 } else { 512 };
                    if !cold {
                        scan(&file, &table, &index, false);
                    }
                    let mut state = repeat + 19u64;
                    for _ in 0..requests {
                        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                        let n = (state >> 32) % COUNT;
                        let key = row_prefix(TABLET, &n.to_be_bytes());
                        let before = if cold {
                            // SAFETY: fd stays open and fadvise does not access user memory.
                            assert_eq!(
                                unsafe {
                                    libc::posix_fadvise(fd.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED)
                                },
                                0
                            );
                            stat("read_bytes:")
                        } else {
                            0
                        };
                        let start = Instant::now();
                        let mut target = key;
                        target.extend_from_slice(&(!1u64).to_be_bytes());
                        if partial {
                            let child = &index[index.partition_point(|c| c.end < target)];
                            child.visit(&file, |m| check(m, &target, n));
                            bytes += child.span().1;
                        } else {
                            let i = table.lower_bound(&target).unwrap().unwrap();
                            let buf = table.read_macroblock(i).unwrap();
                            let block = buf.open().unwrap();
                            let j = block.lower_bound(&target).unwrap().unwrap();
                            check(&block.microblock(j, &mut Vec::new()).unwrap(), &target, n);
                            bytes += table
                                .macros
                                .entry(i, &mut None)
                                .unwrap()
                                .1
                                .object
                                .reference()
                                .first
                                .allocated_bytes(file.block_size())
                                as usize;
                        }
                        latency.push(start.elapsed().as_nanos());
                        if cold {
                            let delta = stat("read_bytes:") - before;
                            physical += delta;
                            misses += usize::from(delta > 0);
                        }
                    }
                    latency.sort_unstable();
                    println!("point,{size},{repeat},{partial},{cold},{requests},{},{},{},{bytes},{physical},{misses}",latency[requests/2],latency[requests*99/100],latency.iter().sum::<u128>());
                    if !cold {
                        let start = Instant::now();
                        let bytes = scan(&file, &table, &index, partial);
                        println!(
                            "scan,{size},{repeat},{partial},{bytes},{}",
                            start.elapsed().as_micros()
                        );
                    }
                }
            }
        }
        let first = &index[0];
        let pos = first.start as u64;
        let byte = read(&file, first.id, first.start, 1)[0];
        file.region(first.id, pos..pos + 1)
            .unwrap()
            .write_at(&[byte ^ 1], 0)
            .result
            .unwrap();
        assert!(matches!(
            first.fetch(&file),
            Err(Error::Format(micro_block::Error::ChecksumMismatch))
        ));
        index[1].fetch(&file).unwrap();
        assert!(table.read_macroblock(0).is_err());
    }
}

#[test]
fn cold_point_read_checks_only_the_selected_child() {
    let dir = Directory::new("checked-point");
    let (file, table) = make_file(&dir.0.join("data"), SIZES[0]);
    // No space even for a leaf or a child directory. Repeated probes must
    // still avoid the damaged neighbor and check their own payload.
    let pressure = table
        .root
        .charge_index(directory::INDEX_BUDGET, directory::INDEX_BUDGET)
        .unwrap();
    let index = children(&file, &table);
    let get = |n: u64| {
        let key = row_prefix(TABLET, &n.to_be_bytes());
        let mut end = key.clone();
        end.extend_from_slice(&[255; 8]);
        table
            .rows(
                (std::ops::Bound::Included(key), std::ops::Bound::Included(end)),
                false,
            )
            .next()
            .unwrap()
    };
    let second = &index[1];
    assert_eq!(second.id, index[0].id);
    let pos = second.start as u64;
    let byte = read(&file, second.id, second.start, 1)[0];
    file.region(second.id, pos..pos + 1)
        .unwrap()
        .write_at(&[byte ^ 1], 0)
        .result
        .unwrap();
    assert!(table.read_macroblock(0).is_err());
    assert!(table.scrub().is_err());
    for _ in 0..2 {
        assert_eq!(get(0).unwrap().data.payload(), payload(0));
    }
    let next = decode_key(&index[0].end).unwrap().0;
    let damaged = u64::from_be_bytes(next.try_into().unwrap()) + 1;
    assert!(matches!(
        get(damaged),
        Err(Error::Block(BlockError::ChecksumMismatch))
    ));
    drop(pressure);
    assert_eq!(get(0).unwrap().key, 0u64.to_be_bytes());
    assert!(get(damaged).is_err());
}

#[test]
fn damaged_directory_rejects_a_cold_point_read() {
    let dir = Directory::new("checked-directory");
    let file = create(&dir.0.join("data"), SIZES[0]);
    let writer = Writer::new_spanning(&file, TABLET, GROWTH, SpaceBudget::default()).unwrap();
    let mut writer = RowWriter::new(writer, PAGE).unwrap();
    for n in 0..80u64 {
        writer
            .append(&PhysicalRow {
                key: n.to_be_bytes().to_vec(),
                version: 1,
                data: transaction::FrozenTabletData::Value(payload(n).as_slice().into()),
            })
            .unwrap();
    }
    let table = writer.finish().unwrap().unwrap();
    let mut pin = None;
    let (_, item) = table.macros.entry(0, &mut pin).unwrap();
    let r = item.object.reference();
    let at = PREFIX as u64 + r.length.get() - 1;
    let byte = read(&file, r.first, at as usize, 1)[0];
    file.region(r.first, at..at + 1)
        .unwrap()
        .write_at(&[byte ^ 1], 0)
        .result
        .unwrap();
    let lo = row_prefix(TABLET, &0u64.to_be_bytes());
    let hi = row_prefix(TABLET, &1u64.to_be_bytes());
    assert!(matches!(
        table
            .rows(
                (std::ops::Bound::Included(lo), std::ops::Bound::Excluded(hi)),
                false
            )
            .next(),
        Some(Err(Error::Block(BlockError::ChecksumMismatch)))
    ));
}

#[test]
fn point_lookup_returns_versions_across_children_in_both_directions() {
    use std::ops::Bound::Included;
    let dir = Directory::new("point-versions");
    let file = create(&dir.0.join("data"), SIZES[0]);
    let writer = Writer::new_spanning(&file, TABLET, GROWTH, SpaceBudget::default()).unwrap();
    let mut writer = RowWriter::new(writer, PAGE).unwrap();
    for n in (1..=40).rev() {
        writer
            .append(&PhysicalRow {
                key: b"k".to_vec(),
                version: n,
                data: transaction::FrozenTabletData::Value(payload(n).as_slice().into()),
            })
            .unwrap();
    }
    writer
        .append(&PhysicalRow {
            key: b"z".to_vec(),
            version: 1,
            data: transaction::FrozenTabletData::Value(payload(0).as_slice().into()),
        })
        .unwrap();
    let table = writer.finish().unwrap().unwrap();
    let lo = row_prefix(TABLET, b"k");
    let mut hi = lo.clone();
    hi.extend([255; 8]);
    for reverse in [false, true] {
        let rows = table.rows((Included(lo.clone()), Included(hi.clone())), reverse);
        let mut expected: Vec<_> = (1..=40).rev().collect();
        if reverse {
            expected.reverse();
        }
        let versions: Vec<_> = rows.map(|r| r.unwrap().version).collect();
        assert_eq!(versions, expected);
    }
}

#[test]
fn local_merge_reopens_with_shared_macros_and_retains_old_reader() {
    verify_merge(1024);
    verify_merge(16384);
}

fn verify_merge(count: u64) {
    use std::sync::Arc;
    use std::ops::{Bound, RangeBounds};
    let dir = Directory::new("reuse");
    let path = dir.0.join("data");
    let file = create(&path, SIZES[0]);
    let rows = || {
        RowWriter::new(
            Writer::new_spanning(&file, TABLET, GROWTH, SpaceBudget::default()).unwrap(),
            PAGE,
        )
        .unwrap()
    };
    let row = |n: u64, version: u64| PhysicalRow {
        key: n.to_be_bytes().to_vec(),
        version,
        data: transaction::FrozenTabletData::Value(payload(n + version).as_slice().into()),
    };
    let mut writer = rows();
    for n in 0..count {
        writer.append(&row(n, 1)).unwrap();
    }
    let base = Arc::new(writer.finish().unwrap().unwrap());
    let mut delta = rows();
    delta.append(&row(512, 2)).unwrap();
    let update = Arc::new(delta.finish().unwrap().unwrap());
    let mut writer = rows();
    let mut rewritten = 0;
    writer
        .merge_ranges::<Error>(&[base.clone(), update.clone()], 2, |writer, lo, hi| {
            for n in 0..count {
                if RangeBounds::<[u8]>::contains(&(lo, hi), n.to_be_bytes().as_slice()) {
                    rewritten += 1;
                    writer.append(&row(n, if n == 512 { 2 } else { 1 }))?;
                }
            }
            Ok(())
        })
        .unwrap();
    let new = writer.finish().unwrap().unwrap();
    assert!((1..16).contains(&rewritten));
    let refs = |t: &Sstable| {
        (0..t.macroblock_count())
            .map(|i| t.macros.entry(i, &mut None).unwrap().1.object.reference())
            .collect::<Vec<_>>()
    };
    let updated = refs(&new);
    let shared = refs(&base).iter().filter(|a| updated.contains(a)).count();
    assert_eq!(shared, base.macros.len() - 1);
    let all = (Bound::Unbounded, Bound::Unbounded);
    assert_eq!(
        base.rows(all.clone(), false).nth(512).unwrap().unwrap().version,
        1
    );
    let refs = [base.reference(), new.reference()];
    drop((base, update, new, file));
    let mut recovery = UnmarkedBlockFile::open_existing(&path, config(SIZES[0])).unwrap();
    let [old, new] = refs.map(|r| Sstable::recover(&mut recovery, TABLET, r).unwrap());
    let file = recovery.finish_marking().unwrap();
    drop(old);
    file.trim_tail(0).unwrap();
    let values = new.rows(all, false).collect::<Result<Vec<_>>>().unwrap();
    assert_eq!(values.len(), count as usize);
    for (n, record) in values.iter().enumerate() {
        assert_eq!(*record, row(n as u64, if n == 512 { 2 } else { 1 }));
    }
}

#[test]
fn paged_index_scans_both_ways_and_rechecks_evicted_leaves() {
    use std::ops::Bound::{Excluded, Included};
    let dir = Directory::new("paged");
    let path = dir.0.join("data");
    let size = 8192;
    let (file, table) = make_file(&path, size);
    let reference = table.reference();
    // Leave space for one ordinary directory page, forcing eviction
    // without depending on the default number of cache slots.
    let _pressure = table
        .root
        .charge_index(directory::INDEX_BUDGET - 24000, directory::INDEX_BUDGET)
        .unwrap();
    let bytes = read_object(&table.root).unwrap();
    assert_eq!(&bytes[..8], &PAGED);
    let root = FlatBlock::new(&bytes[HEADER..]).unwrap();
    assert!(root.row_count() > 9);
    let leaf = BlockId::new(
        root.cell(0, 1).unwrap().as_u64().unwrap(),
        root.cell(0, 2).unwrap().as_u64().unwrap(),
    )
    .unwrap();
    let key = |n: u64| row_prefix(TABLET, &n.to_be_bytes());
    let bounds = (Included(key(11)), Excluded(key(COUNT - 13)));
    for reverse in [true, false] {
        let mut rows = table.rows(bounds.clone(), reverse);
        for i in 11..COUNT - 13 {
            let n = if reverse { COUNT - 14 - (i - 11) } else { i };
            let row = rows.next().unwrap().unwrap();
            assert_eq!(row.key, n.to_be_bytes());
            assert_eq!(row.data.payload(), payload(n));
        }
        assert!(rows.next().is_none());
    }
    // The forward scan displaced the first leaf. Damage it and verify that
    // a disjoint point read succeeds, while a lookup in this leaf reports I/O failure.
    let b = read(&file, leaf, PREFIX, 1)[0];
    file.region(leaf, PREFIX as u64..PREFIX as u64 + 1)
        .unwrap()
        .write_at(&[b ^ 1], 0)
        .result
        .unwrap();
    let get = |n| {
        table
            .rows((Included(key(n)), Excluded(key(n + 1))), false)
            .next()
            .unwrap()
    };
    assert_eq!(get(COUNT - 2).unwrap().data.payload(), payload(COUNT - 2));
    assert!(matches!(get(0), Err(Error::Block(BlockError::ChecksumMismatch))));
    drop((_pressure, table, file));
    let mut recovery = UnmarkedBlockFile::open_existing(&path, config(size)).unwrap();
    assert!(Sstable::recover(&mut recovery, TABLET, reference).is_err());
    assert!(recovery.finish_marking().is_err());
}

#[test]
fn evacuating_a_tree_protects_old_readers_and_recovers_the_new_root() {
    use std::ops::Bound::Unbounded;
    let dir = Directory::new("tree-move");
    let path = dir.0.join("data");
    let size = 8192;
    let file = create(&path, size);
    let build = |count: u64| {
        let writer = Writer::new_spanning(&file, TABLET, GROWTH, SpaceBudget::default()).unwrap();
        let mut w = RowWriter::new(writer, PAGE).unwrap();
        for n in 0..count {
            w.append(&PhysicalRow {
                key: n.to_be_bytes().to_vec(),
                version: 1,
                data: transaction::FrozenTabletData::Value(payload(n).as_slice().into()),
            })
            .unwrap();
        }
        w.finish().unwrap().unwrap()
    };
    let hole = build(4096);
    let limit = hole.root.physical_end();
    let table = build(2048);
    assert!(matches!(table.macros, Index::Paged(_)));
    let mut old = table.rows((Unbounded, Unbounded), false);
    assert_eq!(old.next().unwrap().unwrap().data.payload(), payload(0));
    drop(hole);
    let moved = table.relocate_before(&file, limit, u64::MAX).unwrap().unwrap();
    assert!(!moved.extends_past(limit));
    file.trim_tail(0).unwrap();
    for n in 1..2048 {
        assert_eq!(old.next().unwrap().unwrap().data.payload(), payload(n));
    }
    drop(old);
    drop(table);
    assert!(file.trim_tail(0).unwrap() > 0);
    let reference = moved.reference();
    drop((moved, file));
    let mut f = UnmarkedBlockFile::open_existing(&path, config(size)).unwrap();
    let table = Sstable::recover(&mut f, TABLET, reference).unwrap();
    let _file = f.finish_marking().unwrap();
    let mut rows = table.rows((Unbounded, Unbounded), true);
    for n in (0..2048).rev() {
        assert_eq!(rows.next().unwrap().unwrap().data.payload(), payload(n));
    }
    assert!(rows.next().is_none());
}
