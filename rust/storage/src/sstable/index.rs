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

//! One packed key buffer per page. Offsets are bounded by the on-disk index limit.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use crate::io::{BlockBatch, IndexCharge};
use std::ops::Range;
use std::mem::size_of_val;

// A cached directory pins both the lease and the resolved block object.
pub(super) enum Object<'a> {
    Cached(directory::Cached<'a>),
    Borrowed(&'a BlockObject),
    Owned(BlockObject),
}

impl std::ops::Deref for Object<'_> {
    type Target = BlockObject;

    fn deref(&self) -> &BlockObject {
        match self {
            Self::Cached(dir) => &dir.reader.object,
            Self::Borrowed(object) => object,
            Self::Owned(object) => object,
        }
    }
}

pub(super) struct Entry<'a> {
    /// Highest commit in an independent single-version macro. MAX forces
    /// inspection for pending rows, repeated keys or unclassified blocks.
    pub single_through: u64,
    pub directory: &'a OnceLock<Arc<directory::Slot>>,
    // A page or its published directory already holds the block lease.
    // Acquire a new one only when resolving an uncached on-disk reference.
    pub object: Object<'a>,
}

pub(super) struct Macro<T> {
    single_through: u64,
    pub directory: OnceLock<Arc<directory::Slot>>,
    key: Range<u32>,
    object: T,
}

pub(super) struct PageBuilder<T = BlockObject> {
    entries: Vec<Macro<T>>,
    keys: Vec<u8>,
}

impl<T> Default for PageBuilder<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            keys: Vec::new(),
        }
    }
}

impl<T> PageBuilder<T> {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn last_key(&self) -> Option<&[u8]> {
        self.entries
            .last()
            .map(|entry| &self.keys[entry.key.start as usize..])
    }

    pub fn push(&mut self, key: &[u8], object: T, single_through: u64) -> Result<()> {
        let start = self.keys.len();
        let end = start
            .checked_add(key.len())
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(micro_block::Error::SizeOverflow)?;
        self.entries.try_reserve(1).map_err(BlockError::Memory)?;
        self.keys.try_reserve(key.len()).map_err(BlockError::Memory)?;
        self.keys.extend_from_slice(key);
        self.entries.push(Macro {
            single_through,
            key: start as u32..end,
            object,
            directory: OnceLock::new(),
        });
        Ok(())
    }

    pub fn finish(self) -> Page<T> {
        Page {
            entries: self.entries.into_boxed_slice(),
            keys: self.keys.into_boxed_slice(),
        }
    }
}

pub(super) struct Page<T = BlockObject> {
    entries: Box<[Macro<T>]>,
    keys: Box<[u8]>,
}

impl<T> std::ops::Deref for Page<T> {
    type Target = [Macro<T>];
    fn deref(&self) -> &[Macro<T>] {
        &self.entries
    }
}

impl Page {
    pub fn single(key: &[u8], object: BlockObject) -> Result<Self> {
        let mut page = PageBuilder::default();
        page.push(key, object, u64::MAX)?;
        Ok(page.finish())
    }
}

impl<T> Page<T> {
    fn end(&self, entry: &Macro<T>) -> &[u8] {
        &self.keys[entry.key.start as usize..entry.key.end as usize]
    }

    pub fn key(&self, i: usize) -> &[u8] {
        self.end(&self.entries[i])
    }

    pub fn lower_bound(&self, key: &[u8]) -> Option<usize> {
        let i = self.partition_point(|entry| self.end(entry) < key);
        (i < self.len()).then_some(i)
    }
}

// Keep ordinary leaf reads small. One very long key may occupy its own page.
const ENTRIES: usize = 128;
const KEY_BYTES: usize = 16 << 10;
const INVALID: micro_block::Error = micro_block::Error::InvalidData;

impl PageBuilder {
    pub fn split_before(&self, key: &[u8]) -> bool {
        self.entries.len() >= ENTRIES || (!self.is_empty() && self.keys.len() + key.len() > KEY_BYTES)
    }
}

fn encode<'a>(entries: impl Iterator<Item = (&'a [u8], BlockObjectRef, u64, u64)>) -> Result<Vec<u8>> {
    let mut out = index_writer(INDEX_COLUMNS, MAX_INDEX_BYTES)?;
    for (key, reference, high, single_through) in entries {
        if !append_index(
            &mut out,
            &[
                FlatDatum::RawBytes(key),
                FlatDatum::Bytes(&reference.first.index().to_le_bytes()),
                FlatDatum::Bytes(&reference.first.generation().to_le_bytes()),
                FlatDatum::Bytes(&reference.length.get().to_le_bytes()),
                FlatDatum::Bytes(&high.to_le_bytes()),
                FlatDatum::Bytes(&single_through.to_le_bytes()),
            ],
            MAX_INDEX_BYTES,
        )? {
            return Err(micro_block::Error::SizeOverflow.into());
        }
    }
    Ok(finish_index(&mut out)?)
}

fn decode(data: &[u8], mut visit: impl FnMut(&[u8], BlockObjectRef, u64, u64) -> Result<()>) -> Result<()> {
    let index = FlatBlock::new(data)?;
    if index.row_count() == 0 || index.column_count() != INDEX_COLUMNS {
        return Err(INVALID.into());
    }
    for i in 0..index.row_count() {
        let key = index.cell(i, 0)?.bytes()?;
        if key.is_empty() {
            return Err(INVALID.into());
        }
        let first = BlockId::new(index.cell(i, 1)?.as_u64()?, index.cell(i, 2)?.as_u64()?)?;
        let length = NonZeroU64::new(index.cell(i, 3)?.as_u64()?).ok_or(INVALID)?;
        visit(key, BlockObjectRef { first, length }, index.cell(i, 4)?.as_u64()?, index.cell(i, 5)?.as_u64()?)?;
    }
    Ok(())
}

impl Page {
    pub fn encode(&self) -> Result<Vec<u8>> {
        encode(
            self.iter()
                .map(|m| (self.end(m), m.object.reference(), m.object.physical_end(), m.single_through)),
        )
    }
    fn bytes(&self) -> u64 {
        self.iter().map(|m| m.object.reference().length.get()).sum()
    }
    fn high(&self) -> u64 {
        self.iter().map(|m| m.object.physical_end()).max().unwrap()
    }
}

pub(super) struct Leaf {
    last: Box<[u8]>,
    through: usize,
    disk: BlockObject,
    reservations: Mutex<Option<BlockBatch>>,
    cached: RwLock<Option<Window>>,
    bytes: u64,
    high: u64,
}

impl Leaf {
    pub fn new(prior: &[Self], disk: BlockObject, page: Page) -> Result<Self> {
        let start = prior.last().map_or(0, |l| l.through);
        Ok(Self {
            last: page.key(page.len() - 1).into(),
            through: start.checked_add(page.len()).ok_or(INVALID)?,
            bytes: page.bytes() + disk.reference().length.get(),
            high: page.high().max(disk.physical_end()),
            cached: RwLock::default(),
            reservations: Mutex::new(Some(BlockBatch::pin(page.iter().map(|m| &m.object))?)),
            disk,
        })
    }

    pub fn encode(leaves: &[Self]) -> Result<Vec<u8>> {
        let mut out = index_writer(8, MAX_INDEX_BYTES)?;
        for leaf in leaves {
            let r = leaf.disk.reference();
            if !append_index(
                &mut out,
                &[
                    FlatDatum::RawBytes(&leaf.last),
                    FlatDatum::Bytes(&r.first.index().to_le_bytes()),
                    FlatDatum::Bytes(&r.first.generation().to_le_bytes()),
                    FlatDatum::Bytes(&r.length.get().to_le_bytes()),
                    FlatDatum::Bytes(&leaf.disk.physical_end().to_le_bytes()),
                    FlatDatum::Bytes(&(leaf.through as u64).to_le_bytes()),
                    FlatDatum::Bytes(&leaf.bytes.to_le_bytes()),
                    FlatDatum::Bytes(&leaf.high.to_le_bytes()),
                ],
                MAX_INDEX_BYTES,
            )? {
                return Err(micro_block::Error::SizeOverflow.into());
            }
        }
        Ok(finish_index(&mut out)?)
    }

    fn load(&self, first: usize) -> Result<Page<(BlockObjectRef, u64)>> {
        let mut builder = PageBuilder::default();
        let mut bytes = self.disk.reference().length.get();
        let mut high = self.disk.physical_end();
        decode(&read_object(&self.disk)?, |key, r, end, single_through| {
            if builder.last_key().is_some_and(|last| last > key)
                || r.length.get() > MAX_SPANNING_MACRO_BYTES.max(self.disk.payload_capacity()) as u64
            {
                return Err(INVALID.into());
            }
            high = high.max(end);
            bytes = bytes.checked_add(r.length.get()).ok_or(INVALID)?;
            builder.push(key, (r, end), single_through)
        })?;
        if bytes != self.bytes || high != self.high {
            return Err(INVALID.into());
        }
        let page = builder.finish();
        if page.len() != self.through - first || page.key(page.len() - 1) != self.last.as_ref() {
            return Err(INVALID.into());
        }
        Ok(page)
    }
}

pub(super) type Window = Arc<IndexPage>;

pub(super) struct IndexPage {
    first: usize,
    page: Page<(BlockObjectRef, u64)>,
    leaf: usize,
    referenced: AtomicBool,
    // Eviction unlinks the page. Keep charging until its last reader leaves.
    charge: Option<IndexCharge>,
}

impl IndexPage {
    fn covers(&self, i: usize) -> bool {
        i >= self.first && i - self.first < self.page.len()
    }
}

impl Leaf {
    fn cached(&self) -> Option<Window> {
        let slot = self.cached.read().unwrap();
        let page = slot.as_ref()?;
        if !page.referenced.load(Ordering::Relaxed) {
            page.referenced.store(true, Ordering::Relaxed);
        }
        Some(page.clone())
    }
}

pub(super) struct Tree {
    high: u64,
    leaves: Box<[Leaf]>,
    // Only a miss in this tree can evict a leaf. Once every leaf has a
    // charged slot there can be no more misses for this immutable root.
    resident: OnceLock<Box<[Window]>>,
    // Only admission and eviction need the queue. Take this lock before
    // locking a slot, and never hold either lock while loading a leaf.
    clock: Mutex<std::collections::VecDeque<usize>>,
}

impl Tree {
    fn page<'a>(&'a self, leaf: usize, pin: &'a mut Option<Window>) -> Result<&'a IndexPage> {
        if let Some(pages) = self.resident.get() {
            return Ok(&pages[leaf]);
        }
        if pin.as_ref().is_none_or(|w| w.leaf != leaf) {
            *pin = Some(self.load(leaf)?);
        }
        Ok(pin.as_deref().unwrap())
    }

    fn load(&self, i: usize) -> Result<Window> {
        let leaf = &self.leaves[i];
        if let Some(window) = leaf.cached() {
            return Ok(window);
        }
        let first = if i == 0 { 0 } else { self.leaves[i - 1].through };
        let page = leaf.load(first)?;
        let bytes = size_of::<IndexPage>()
            + page.keys.len()
            + size_of_val(page.entries.as_ref())
            + 3 * size_of::<usize>(); // Arc counters and one clock slot
        let mut clock = self.clock.lock().unwrap();
        if let Some(window) = leaf.cached() {
            return Ok(window);
        }
        // A reader can mark a page between passes. Bound second chances
        // to one turn so admission cannot starve under sustained traffic.
        let mut chances = clock.len();
        let charge = loop {
            if let Some(charge) = leaf.disk.charge_index(bytes, directory::INDEX_BUDGET) {
                break Some(charge);
            }
            let Some(victim) = clock.pop_back() else { break None };
            let mut slot = self.leaves[victim].cached.write().unwrap();
            if chances > 0 && slot.as_ref().unwrap().referenced.swap(false, Ordering::Relaxed) {
                clock.push_front(victim);
            } else {
                slot.take();
            }
            chances = chances.saturating_sub(1);
        };
        let window = Arc::new(IndexPage {
            first,
            page,
            leaf: i,
            referenced: AtomicBool::new(false),
            charge,
        });
        if window.charge.is_some() {
            *leaf.cached.write().unwrap() = Some(window.clone());
            clock.push_front(i);
            if clock.len() == self.leaves.len() {
                // Replace the clock's word per page with a handle in key order.
                // Slots stay populated for concurrent loads already in flight.
                *clock = Default::default();
                self.resident.get_or_init(|| self.leaves.iter().map(|leaf| {
                    leaf.cached.read().unwrap().as_ref().unwrap().clone()
                }).collect());
            }
        }
        Ok(window)
    }
}

pub(super) enum Index {
    Small(Page),
    Paged(Box<Tree>),
}

impl Index {
    pub fn small(page: Page) -> Self {
        Self::Small(page)
    }
    pub fn paged(leaves: Vec<Leaf>) -> Self {
        Self::Paged(Box::new(Tree {
            high: leaves.iter().map(|l| l.high).max().unwrap(),
            leaves: leaves.into_boxed_slice(),
            resident: OnceLock::new(),
            clock: Mutex::default(),
        }))
    }
    pub fn len(&self) -> usize {
        match self {
            Self::Small(p) => p.len(),
            Self::Paged(t) => t.leaves.last().unwrap().through,
        }
    }
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Small(p) => p.bytes(),
            Self::Paged(t) => t.leaves.iter().map(|l| l.bytes).sum(),
        }
    }
    pub fn index_past(&self, limit: u64) -> bool {
        matches!(self, Self::Paged(t) if t.leaves.iter().any(|l| l.disk.physical_end() > limit))
    }
    pub fn high(&self) -> u64 {
        match self {
            Self::Small(p) => p.high(),
            Self::Paged(t) => t.high,
        }
    }
    pub fn last(&self) -> &[u8] {
        match self {
            Self::Small(p) => p.key(p.len() - 1),
            Self::Paged(t) => &t.leaves.last().unwrap().last,
        }
    }
    // A scan pins only its current page, including when no cache space
    // is available. The resident root needs neither a pin nor a heap wrapper.
    pub fn entry<'a>(&'a self, i: usize, pin: &'a mut Option<Window>) -> Result<(&'a [u8], Entry<'a>)> {
        if i >= self.len() {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        Ok(match self {
            Self::Small(page) => (
                page.key(i),
                Entry {
                    single_through: page[i].single_through,
                    directory: &page[i].directory,
                    object: match page[i].directory.get().and_then(|s| s.get()) {
                        Some(dir) => Object::Cached(dir),
                        None => Object::Borrowed(&page[i].object),
                    },
                },
            ),
            Self::Paged(tree) => {
                let leaf = match pin.as_ref() {
                    Some(window) if window.covers(i) => window.leaf,
                    _ => tree.leaves.partition_point(|leaf| leaf.through <= i),
                };
                let window = tree.page(leaf, pin)?;
                let local = i - window.first;
                let m = &window.page[local];
                (
                    window.page.key(local),
                    Entry {
                        single_through: m.single_through,
                        directory: &m.directory,
                        object: match m.directory.get().and_then(|s| s.get()) {
                            Some(dir) => Object::Cached(dir),
                            None => Object::Owned(tree.leaves[window.leaf].disk.related(m.object.0, m.object.1)?),
                        },
                    },
                )
            }
        })
    }

    pub fn seek(&self, key: &[u8], pin: &mut Option<Window>) -> Result<Option<usize>> {
        match self {
            Self::Small(p) => Ok(p.lower_bound(key)),
            Self::Paged(t) => {
                let i = t.leaves.partition_point(|l| l.last.as_ref() < key);
                if i == t.leaves.len() {
                    return Ok(None);
                }
                let w = t.page(i, pin)?;
                Ok(Some(w.first + w.page.lower_bound(key).ok_or(INVALID)?))
            }
        }
    }
}

// Mark every reachable fragment while allocation is disabled. Validate data as
// before, then discard each decoded leaf before advancing to the next one.
fn recover_page(
    file: &mut UnmarkedBlockFile,
    bytes: &[u8],
    previous: Option<&[u8]>,
    seen: &mut BTreeSet<u64>,
) -> Result<Page> {
    let mut page = PageBuilder::default();
    decode(bytes, |end, r, high, single_through| {
        if r.length.get()
            > file
                .object_payload_capacity()
                .max(MAX_SPANNING_MACRO_BYTES as u64)
            || !seen.insert(r.first.index())
            || page.split_before(end)
        {
            return Err(INVALID.into());
        }
        let object = file.descriptor(r, BlockKind::Data, high)?;
        if file.uses_bitmap() {
            if page.last_key().or(previous).is_some_and(|prior| prior > end) {
                return Err(INVALID.into());
            }
            return page.push(end, object, single_through);
        }
        let bytes = read_object(&object)?;
        let block = macro_block::Block::open(&bytes)?;
        let mut scratch = Vec::new();
        let child = block.projected(0, &mut scratch, Some(&[0]))?;
        let first = child.cell(0, 0)?.bytes()?;
        if block.end_key()? != end || page.last_key().or(previous).is_some_and(|prior| prior > first) {
            return Err(INVALID.into());
        }
        page.push(end, object, single_through)
    })?;
    Ok(page.finish())
}

impl Index {
    pub fn recover(
        file: &mut UnmarkedBlockFile,
        root: &[u8],
        paged: bool,
        seen: &mut BTreeSet<u64>,
    ) -> Result<Self> {
        if !paged {
            return Ok(Self::small(recover_page(file, root, None, seen)?));
        }
        let mut leaves: Vec<Leaf> = Vec::new();
        let root = FlatBlock::new(root)?;
        if root.row_count() == 0 || root.column_count() != 8 {
            return Err(INVALID.into());
        }
        for i in 0..root.row_count() {
            let key = root.cell(i, 0)?.bytes()?;
            let num = |c| root.cell(i, c)?.as_u64();
            let first = BlockId::new(num(1)?, num(2)?)?;
            let length = NonZeroU64::new(num(3)?).ok_or(INVALID)?;
            let r = BlockObjectRef { first, length };
            if key.is_empty() || length.get() > MAX_INDEX_BYTES as u64 || !seen.insert(first.index()) {
                return Err(INVALID.into());
            }
            let disk_high = num(4)?;
            let disk = file.descriptor(r, BlockKind::Metadata, disk_high)?;
            let through = usize::try_from(num(5)?).map_err(|_| INVALID)?;
            let bytes = num(6)?;
            let high = num(7)?;
            let prior = leaves.last().map_or(0, |l| l.through);
            if through <= prior
                || through - prior > ENTRIES
                || high < disk_high
                || bytes <= r.length.get()
                || leaves.last().is_some_and(|l| l.last.as_ref() > key)
            {
                return Err(INVALID.into());
            }
            if file.uses_bitmap() {
                leaves.push(Leaf {
                    disk,
                    bytes,
                    high,
                    through,
                    last: key.into(),
                    cached: RwLock::default(),
                    reservations: Mutex::new(None),
                });
                continue;
            }
            let page = recover_page(
                file,
                &read_object(&disk)?,
                leaves.last().map(|l| l.last.as_ref()),
                seen,
            )?;
            if key != page.key(page.len() - 1) {
                return Err(INVALID.into());
            }
            let leaf = Leaf::new(&leaves, disk, page)?;
            if leaf.high != high || leaf.bytes != bytes || leaf.through != through {
                return Err(INVALID.into());
            }
            leaves.push(leaf);
        }
        Ok(Self::paged(leaves))
    }
}

impl Writer<'_> {
    pub(super) fn flush_leaf(&mut self) -> Result<()> {
        let page = std::mem::take(&mut self.macros).finish();
        let mut writer = BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Metadata)?;
        writer.append(&page.encode()?)?;
        let disk = writer.finish()?;
        self.leaves.push(Leaf::new(&self.leaves, disk, page)?);
        Ok(())
    }
}

impl Sstable {
    /// Register only replaced tables. Every cursor owns or borrows its
    /// SSTable, including while it decodes deferred overflow values.
    pub fn retirement_guard(&self) -> std::sync::Weak<()> {
        Arc::downgrade(self.retirement.get_or_init(|| Arc::new(())))
    }

    pub fn installed(&self) {
        if let Index::Paged(tree) = &self.macros {
            for leaf in &tree.leaves {
                leaf.reservations.lock().unwrap().take();
            }
        }
    }

    pub fn physical_ids(&self) -> Result<Vec<BlockId>> {
        let mut ids = Vec::new();
        self.root.append_ids(&mut ids)?;
        if self.inline.is_some() {
            return Ok(ids);
        }
        for o in &self.overflow {
            o.append_ids(&mut ids)?
        }
        match &self.macros {
            Index::Small(page) => {
                for entry in page.iter() {
                    entry.object.append_ids(&mut ids)?
                }
            }
            Index::Paged(tree) => {
                for (i, leaf) in tree.leaves.iter().enumerate() {
                    leaf.disk.append_ids(&mut ids)?;
                    if let Some(batch) = leaf.reservations.lock().unwrap().as_ref() {
                        batch.append_ids(&mut ids)?;
                    } else {
                        let w = tree.load(i)?;
                        for m in w.page.iter() {
                            leaf.disk.related(m.object.0, m.object.1)?.append_ids(&mut ids)?;
                        }
                    }
                }
            }
        }
        Ok(ids)
    }

    /// Full integrity walk, independent of the projection and directory caches.
    pub fn scrub(&self) -> Result<()> {
        read_object(&self.root)?;
        for o in &self.overflow {
            read_object(o)?;
        }
        if let Index::Paged(tree) = &self.macros {
            let mut first = 0;
            for leaf in &tree.leaves {
                leaf.load(first)?;
                first = leaf.through;
            }
        }
        let mut pin = None;
        let mut previous = Vec::new();
        for i in 0..self.macros.len() {
            let (end, entry) = self.macros.entry(i, &mut pin)?;
            let bytes = self.read_entry(&entry)?;
            let block = bytes.open()?;
            if block.end_key()? != end {
                return Err(INVALID.into());
            }
            let mut scratch = Vec::new();
            for child in 0..block.microblock_count() {
                let micro = block.projected(child, &mut scratch, None)?;
                if micro.cell(0, 0)?.bytes()? < previous.as_slice() {
                    return Err(INVALID.into());
                }
                previous = micro.cell(micro.row_count() - 1, 0)?.bytes()?.to_vec();
            }
        }
        Ok(())
    }
}

#[test]
fn a_busy_table_can_cache_its_index_after_other_tables_fill_the_file_budget() {
    use crate::io::{thread_block_reads, BlockConfig, FileSize};
    use storage_row::{FrozenRowVersion, FrozenTabletData};

    let path = std::env::temp_dir().join(format!("index-pages-{}", std::process::id()));
    let file = UnmarkedBlockFile::open(
        &path,
        BlockConfig {
            block_size: 65536,
            initial_size: FileSize::Bytes(16 << 20),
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
    let tables: Vec<_> = (1..=4)
        .map(|id| {
            let writer = Writer::new(
                &file,
                TabletId(id),
                8192,
                GrowthPolicy { max_bytes: 16 << 20, next_bytes: 0 },
                SpaceBudget::default(),
            )
            .unwrap();
            let mut rows = RowWriter::new(writer, 4096).unwrap();
            let mut seed = id;
            for i in 1..=128 {
                let mut key = [i; 1024];
                for byte in &mut key[1..] {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    *byte = seed as u8;
                }
                rows.append_version(
                    &key,
                    FrozenRowVersion::Committed { version: 1 },
                    &FrozenTabletData::Value(Arc::from([i; 128])),
                )
                .unwrap();
            }
            rows.finish().unwrap().unwrap()
        })
        .collect();
    // Leave space for the current index page, but not all four.
    let limit = directory::INDEX_BUDGET;
    let pressure = tables[0].root.charge_index(limit - 24 * 1024, limit).unwrap();
    for table in tables.iter().chain(&tables[..1]) {
        let before = thread_block_reads();
        assert_eq!(table.lower_bound(b"").unwrap(), Some(0));
        let reads = thread_block_reads();
        assert!(reads > before);
        assert_eq!(table.lower_bound(b"").unwrap(), Some(0));
        assert_eq!(thread_block_reads(), reads);
    }
    drop((pressure, tables, file));
    std::fs::remove_file(path).unwrap();
}
