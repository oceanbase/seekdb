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
use std::sync::{Arc, Mutex};
use storage_io::{BatchLocation, BlockBatch, IndexCharge};
use std::ops::Range;
use std::mem::size_of_val;

pub(super) struct Entry<'a> {
    pub directory: &'a OnceLock<Option<Box<directory::Directory>>>,
    pub object: BlockObject,
}

pub(super) struct Macro<T> {
    pub directory: OnceLock<Option<Box<directory::Directory>>>,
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

    pub fn push(&mut self, key: &[u8], object: T) -> Result<()> {
        let start = self.keys.len();
        let end = start
            .checked_add(key.len())
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(micro_block::Error::SizeOverflow)?;
        self.entries.try_reserve(1).map_err(BlockError::Memory)?;
        self.keys.try_reserve(key.len()).map_err(BlockError::Memory)?;
        self.keys.extend_from_slice(key);
        self.entries.push(Macro {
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
        page.push(key, object)?;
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

fn encode<'a>(entries: impl Iterator<Item = (&'a [u8], BlockObjectRef)>) -> Result<Vec<u8>> {
    let mut out = index_writer(INDEX_COLUMNS, MAX_INDEX_BYTES)?;
    for (key, reference) in entries {
        if !append_index(
            &mut out,
            &[
                FlatDatum::RawBytes(key),
                FlatDatum::Bytes(&reference.first.index().to_le_bytes()),
                FlatDatum::Bytes(&reference.first.generation().to_le_bytes()),
                FlatDatum::Bytes(&reference.length.get().to_le_bytes()),
            ],
            MAX_INDEX_BYTES,
        )? {
            return Err(micro_block::Error::SizeOverflow.into());
        }
    }
    Ok(finish_index(&mut out)?)
}

fn decode(data: &[u8], mut visit: impl FnMut(&[u8], BlockObjectRef) -> Result<()>) -> Result<()> {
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
        visit(key, BlockObjectRef { first, length })?;
    }
    Ok(())
}

impl Page {
    pub fn encode(&self) -> Result<Vec<u8>> {
        encode(self.iter().map(|m| (self.end(m), m.object.reference())))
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
    data: BlockBatch,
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
            data: BlockBatch::pin(page.iter().map(|m| &m.object))?,
            disk,
        })
    }

    pub fn encode(leaves: &[Self]) -> Result<Vec<u8>> {
        encode(leaves.iter().map(|l| (l.last.as_ref(), l.disk.reference())))
    }

    fn load(&self, first: usize) -> Result<Page<BatchLocation>> {
        let mut builder = PageBuilder::default();
        let mut batch = self.data.objects();
        decode(&read_object(&self.disk)?, |key, r| {
            builder.push(key, batch.take(r)?)
        })?;
        batch.finish()?;
        let page = builder.finish();
        if page.len() != self.through - first || page.key(page.len() - 1) != self.last.as_ref() {
            return Err(INVALID.into());
        }
        Ok(page)
    }
}

#[derive(Clone)]
pub(super) struct Window {
    pub first: usize,
    page: Arc<Page<BatchLocation>>,
}
impl Window {
    pub fn covers(&self, i: usize) -> bool {
        i >= self.first && i - self.first < self.page.len()
    }
}

pub(super) struct Tree {
    leaves: Box<[Leaf]>,
    cache: Mutex<std::collections::VecDeque<(Window, IndexCharge)>>,
}

impl Tree {
    fn load(&self, i: usize) -> Result<Window> {
        let first = if i == 0 { 0 } else { self.leaves[i - 1].through };
        let hit = |cache: &mut std::collections::VecDeque<(Window, IndexCharge)>| {
            let pos = cache.iter().position(|(w, _)| w.first == first)?;
            let item = cache.remove(pos)?;
            let window = item.0.clone();
            cache.push_front(item);
            Some(window)
        };
        if let Some(window) = hit(&mut self.cache.lock().unwrap()) {
            return Ok(window);
        }
        // No mutex spans disk I/O. A concurrent fill wins on the second check.
        let leaf = &self.leaves[i];
        let page = leaf.load(first)?;
        let bytes = size_of_val(&page)
            + page.keys.len()
            + size_of_val(page.entries.as_ref())
            + 2 * size_of::<usize>()
            + size_of::<(Window, IndexCharge)>();
        let window = Window {
            first,
            page: Arc::new(page),
        };
        let mut cache = self.cache.lock().unwrap();
        if let Some(existing) = hit(&mut cache) {
            return Ok(existing);
        }
        // Evict from this table before falling back to an uncached cursor.
        loop {
            if let Some(charge) = leaf.disk.charge_index(bytes, directory::INDEX_BUDGET) {
                cache.push_front((window.clone(), charge));
                break;
            }
            if cache.pop_back().is_none() {
                break;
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
            leaves: leaves.into_boxed_slice(),
            cache: Mutex::default(),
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
            Self::Paged(t) => t.leaves.iter().map(|l| l.high).max().unwrap(),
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
                    directory: &page[i].directory,
                    object: page[i].object.clone(),
                },
            ),
            Self::Paged(tree) => {
                if pin.as_ref().is_none_or(|w| !w.covers(i)) {
                    *pin = Some(tree.load(tree.leaves.partition_point(|leaf| leaf.through <= i))?);
                }
                let window = pin.as_ref().unwrap();
                let local = i - window.first;
                let m = &window.page[local];
                (
                    window.page.key(local),
                    Entry {
                        directory: &m.directory,
                        object: m.object.open()?,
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
                if pin.as_ref().is_none_or(|w| !w.covers(t.leaves[i].through - 1)) {
                    *pin = Some(t.load(i)?);
                }
                let w = pin.as_ref().unwrap();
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
    decode(bytes, |end, r| {
        if r.length.get()
            > file
                .object_payload_capacity()
                .max(MAX_SPANNING_MACRO_BYTES as u64)
            || !seen.insert(r.first.index())
            || page.split_before(end)
        {
            return Err(INVALID.into());
        }
        let object = file.recover_object(r, BlockKind::Data)?;
        let bytes = read_object(&object)?;
        let block = macro_block::Block::open(&bytes)?;
        let mut scratch = Vec::new();
        let child = block.projected(0, &mut scratch, Some(&[0]))?;
        let first = child.cell(0, 0)?.bytes()?;
        if block.end_key()? != end || page.last_key().or(previous).is_some_and(|prior| prior > first) {
            return Err(INVALID.into());
        }
        page.push(end, object)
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
        decode(root, |key, r| {
            if r.length.get() > MAX_INDEX_BYTES as u64 || !seen.insert(r.first.index()) {
                return Err(INVALID.into());
            }
            let disk = file.recover_object(r, BlockKind::Metadata)?;
            let page = recover_page(
                file,
                &read_object(&disk)?,
                leaves.last().map(|l| l.last.as_ref()),
                seen,
            )?;
            if key != page.key(page.len() - 1) {
                return Err(INVALID.into());
            }
            leaves.push(Leaf::new(&leaves, disk, page)?);
            Ok(())
        })?;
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
