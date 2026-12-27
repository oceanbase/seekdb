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

use crate::io::bitmap::{Bitmap, Fit, Map, Summary, SHARD_PAGES};
use crate::io::extents::FreeSpace;
use crate::io::{
    capacity, encode_block_header, validate_block_header, BlockError, FileSize, GrowthPolicy,
    HEADER_PAGE_SIZE,
};
use file_io::{allocate, AlignedBuffer, Allocation, ExclusiveFile, Transfer};
use std::collections::BTreeMap;
use std::collections::{HashMap, VecDeque};
const PAGE: u64 = HEADER_PAGE_SIZE as u64;
// A signed file offset has 51 page bits. Zero in the length field means a full configured block.
const PAGE_BITS: u32 = 51;
const PAGE_MASK: u64 = (1 << PAGE_BITS) - 1;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const MAX_GENERATION: u64 = (1 << 60) - 1;

/// The identity recorded in persistent metadata. An index alone cannot address
/// a block once that position has been reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockId {
    index: u64,
    generation: u64,
}

impl BlockId {
    pub fn new(index: u64, generation: u64) -> Result<Self, BlockError> {
        if index & PAGE_MASK == 0 || index > i64::MAX as u64 {
            return Err(BlockError::InvalidBlock(index));
        }
        if generation > MAX_GENERATION {
            return Err(BlockError::InvalidInput("invalid block generation"));
        }
        Ok(Self { index, generation })
    }

    pub fn index(self) -> u64 {
        self.index
    }

    pub fn generation(self) -> u64 {
        self.generation
    }

    pub fn offset(self) -> u64 {
        (self.index & PAGE_MASK) * PAGE
    }

    pub fn allocated_bytes(self, full: u64) -> u64 {
        match self.index >> PAGE_BITS {
            0 => full,
            n => n * PAGE,
        }
    }
    fn check_range(self, range: &Range<u64>, block_size: u64) -> Result<(), BlockError> {
        if range.start > range.end || range.end > self.allocated_bytes(block_size) {
            return Err(BlockError::InvalidInput("range exceeds physical block"));
        }
        Ok(())
    }

    fn start(self) -> usize {
        (self.index & PAGE_MASK) as usize
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum BlockKind {
    Metadata,
    Data,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockMember {
    pub id: BlockId,
    pub kind: BlockKind,
}

#[derive(Clone, Copy, Debug)]
pub struct BlockConfig {
    pub block_size: u64,
    pub initial_size: FileSize,
    pub direct_io: bool,
    pub punch_holes: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SpaceBudget {
    pub reserved_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockSnapshot {
    pub block_size: u64,
    pub capacity: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub pending_release_blocks: u64,
    pub reclamation_failures: u64,
    pub published_data_blocks: u64,
    pub published_metadata_blocks: u64,
}

enum Slot {
    Unknown {
        leases: u32,
    },
    Live {
        generation: u64,
        raw_owner: bool,
        owners: u32,
        leases: u32,
        published_data: u32,
        published_metadata: u32,
    },
    Pending {
        leases: u32,
    },
}

struct State {
    // With a durable map, slots and free describe temporary reservations only.
    fenced: bool,
    map: Option<Map>,
    reads: HashMap<u64, usize>,
    slots: HashMap<u64, Slot>,
    pages: usize,
    full: usize,
    last_generation: u64,
    recovering: bool,
    free: FreeSpace,
    retired: VecDeque<u64>,
    punch_holes: bool,
    reclamation_failures: u64,
}

struct Inner {
    span_cache: super::span_cache::SpanCache,
    indexes: Arc<super::index_budget::Budget>,
    file: file_io::PositionedFile,
    path: PathBuf,
    block_size: u64,
    state: Mutex<State>,
}

pub struct UnmarkedBlockFile {
    inner: Arc<Inner>,
    marking_valid: bool,
}

pub struct BlockFile {
    inner: Arc<Inner>,
}

/// Keeps a set of blocks readable until its last owner drops it.
#[derive(Clone)]
pub struct BlockGroup(Arc<GroupHold>);

// An unmanaged owner prevents reuse itself. In bitmap files a provisional
// owner can become durable, so ordinary holds still need a separate lease.
// A resolved read can instead pin the durable extent until the last clone.
enum Protection {
    Owned,
    Managed,
    DurableRead(u64),
}

struct GroupHold {
    protection: Protection,
    inner: Arc<Inner>,
    blocks: HeldBlocks,
    published: AtomicBool,
}

enum HeldBlocks {
    Single([BlockMember; 1]),
    Many(Vec<BlockMember>),
}

impl HeldBlocks {
    // Unlike arbitrary groups, a fragment chain must preserve logical order.
    // Validate identities before registration, even for a corrupt recovered chain.
    fn chain(members: Vec<BlockMember>) -> Result<Self, BlockError> {
        if let [member] = members.as_slice() {
            return Ok(Self::Single([*member]));
        }
        if members.is_empty() || Self::new(&members)?.members().len() != members.len() {
            return Err(BlockError::InvalidHeader);
        }
        Ok(Self::Many(members))
    }

    fn new(members: &[BlockMember]) -> Result<Self, BlockError> {
        if let [member] = members {
            return Ok(Self::Single([*member]));
        }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(members.len())?;
        blocks.extend_from_slice(members);
        // Prefer the data classification if an identity is used in both roles.
        blocks.sort_unstable_by_key(|block| {
            (
                block.id.index,
                block.id.generation,
                std::cmp::Reverse(block.kind),
            )
        });
        blocks.dedup_by_key(|block| block.id);
        for pair in blocks.windows(2) {
            if pair[0].id.index == pair[1].id.index {
                return Err(BlockError::StaleBlock(pair[0].id.index));
            }
        }
        Ok(Self::Many(blocks))
    }

    fn members(&self) -> &[BlockMember] {
        match self {
            Self::Single(members) => members,
            Self::Many(members) => members,
        }
    }
}

struct RegionLease {
    durable: bool,
    cacheable: bool,
    inner: Arc<Inner>,
    index: u64,
}

#[derive(Clone)]
enum RegionPin {
    Lease(Arc<RegionLease>),
    Group(BlockGroup),
}

impl RegionPin {
    fn inner(&self) -> &Inner {
        match self {
            Self::Lease(lease) => &lease.inner,
            Self::Group(group) => &group.0.inner,
        }
    }
}

/// Keeps a block unavailable for reuse until all regions sharing its lease retire.
#[derive(Clone)]
pub struct BlockRegion {
    lease: RegionPin,
    start: u64,
    length: u64,
}

fn block_count(bytes: u64, block_size: u64) -> Result<usize, BlockError> {
    if bytes <= block_size || bytes > i64::MAX as u64 || !bytes.is_multiple_of(block_size) {
        return Err(BlockError::InvalidInput(
            "invalid physical block file length",
        ));
    }
    usize::try_from(bytes / block_size)
        .map_err(|_| BlockError::InvalidInput("physical block count exceeds address space"))
}

fn check_space(path: &Path, additional: u64, budget: SpaceBudget) -> Result<(), BlockError> {
    if additional
        > file_io::space(path)?
            .available
            .saturating_sub(budget.reserved_bytes)
    {
        return Err(BlockError::Exhausted);
    }
    Ok(())
}

struct CreatedEntry {
    parent: file_io::Directory,
    name: std::ffi::OsString,
    identity: Option<file_io::FileIdentity>,
}

enum InitialFile {
    Unlocked(File),
    Locked(ExclusiveFile),
}
impl InitialFile {
    fn close(self) -> io::Result<()> {
        match self {
            Self::Unlocked(file) => file_io::close_file(file),
            Self::Locked(file) => file.close(),
        }
    }
}

impl UnmarkedBlockFile {
    pub fn use_bitmap(
        &mut self,
        generation: u64,
        summaries: BTreeMap<usize, Summary>,
        load: impl Fn(usize) -> Result<Bitmap, BlockError> + Send + Sync + 'static,
    ) -> Result<(), BlockError> {
        self.check_marking()?;
        let mut state = self.inner.lock();
        if generation > MAX_GENERATION
            || state.map.is_some()
            || !state.slots.is_empty()
            || summaries.iter().any(|(n, s)| {
                n.checked_mul(SHARD_PAGES)
                    .and_then(|v| v.checked_add(s.high()))
                    .is_none_or(|end| end > state.pages)
            })
        {
            return Err(BlockError::InvalidHeader);
        }
        state.last_generation = generation;
        state.map = Some(Map::new(summaries, Arc::new(load)));
        Ok(())
    }

    pub fn uses_bitmap(&self) -> bool {
        self.inner.lock().map.is_some()
    }

    pub fn block_size(&self) -> u64 {
        self.inner.block_size
    }

    /// The caller must control the pathname and its ancestors during creation,
    /// including the working directory for relative paths. The file lock does
    /// not prevent another actor from replacing the directory entry.
    pub fn open(
        path: &Path,
        config: BlockConfig,
        budget: SpaceBudget,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self, BlockError> {
        Self::open_with(
            path,
            true,
            config,
            budget,
            durability,
            summary,
            file_io::extend_file,
            |parent, name, identity| parent.remove_created_file(name, identity),
        )
    }

    /// Open a published data file without creating it if the path is missing.
    pub fn open_existing(path: &Path, config: BlockConfig) -> Result<Self, BlockError> {
        Self::open_with(
            path,
            false,
            config,
            SpaceBudget::default(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
            file_io::extend_file,
            |parent, name, identity| parent.remove_created_file(name, identity),
        )
    }

    pub(crate) fn open_with(
        path: &Path,
        allow_create: bool,
        config: BlockConfig,
        budget: SpaceBudget,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
        extend: impl FnOnce(&File, u64) -> io::Result<()>,
        remove: impl FnOnce(
            &file_io::Directory,
            &std::ffi::OsStr,
            file_io::FileIdentity,
        ) -> io::Result<()>,
    ) -> Result<Self, BlockError> {
        summary.clear();
        crate::io::header::check_block_size(config.block_size)?;
        let parent_path = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let (file, mut created, initial_size) =
            match file_io::open_read_write(path, config.direct_io) {
                Ok(file) => (file, None, 0),
                Err(error) if allow_create && error.kind() == io::ErrorKind::NotFound => {
                    let initial_size = config.initial_size.resolve(
                        config.block_size,
                        0,
                        file_io::space(parent_path)?,
                        budget,
                    )?;
                    block_count(initial_size, config.block_size)?;
                    let parent = file_io::Directory::open_with(
                        parent_path,
                        file_io::BindingRequirement::ResolvedPathAllowed,
                    )?;
                    let name = path
                        .file_name()
                        .ok_or(BlockError::InvalidInput("missing creation leaf"))?
                        .to_owned();
                    let file = file_io::create_new_read_write(path, 0o644, config.direct_io)?;
                    (
                        file,
                        Some(CreatedEntry {
                            parent,
                            name,
                            identity: None,
                        }),
                        initial_size,
                    )
                }
                Err(error) => return Err(error.into()),
            };
        let identified = (|| {
            if let Some(created) = &mut created {
                created.identity = Some(file_io::FileIdentity::of(&file)?);
            }
            Ok::<_, BlockError>(())
        })();
        if let Err(primary) = identified {
            return Err(cleanup_creation(
                primary,
                InitialFile::Unlocked(file),
                created,
                remove,
            ));
        }
        let file = match ExclusiveFile::try_new_retaining(file) {
            Ok(file) => file,
            Err((error, file)) => {
                return Err(cleanup_creation(
                    error.into(),
                    InitialFile::Unlocked(file),
                    created,
                    remove,
                ));
            }
        };
        let initialized = (|| {
            #[cfg(not(windows))]
            if config.direct_io {
                file_io::enable_direct_io(file.as_file())?;
            }
            let mut page = AlignedBuffer::zeroed(HEADER_PAGE_SIZE, HEADER_PAGE_SIZE)?;
            if created.is_some() {
                extend(file.as_file(), initial_size)?;
                encode_block_header(config.block_size, page.as_mut_slice())?;
                file_io::write_all_at(file.as_file(), page.as_slice(), 0)?;
                file_io::order_file_writes(file.as_file())?;
                file_io::sync_directory_with(durability, parent_path, summary)
                    .map_err(|source| BlockError::DirectorySync {
                        path: parent_path.to_owned(),
                        source,
                    })?;
                file_io::order_device_writes(file.as_file())?;
            } else {
                let read = file_io::read_up_to_at(file.as_file(), page.as_mut_slice(), 0);
                read.result?;
                if read.bytes != HEADER_PAGE_SIZE {
                    return Err(BlockError::InvalidHeader);
                }
                validate_block_header(config.block_size, page.as_slice())?;
            }
            let bytes = file.as_file().metadata()?.len();
            block_count(bytes, config.block_size)?;
            let pages = usize::try_from(bytes / PAGE).map_err(|_| BlockError::InvalidHeader)?;
            let mut free = FreeSpace::default();
            free.release(1, pages);
            Ok(State {
                fenced: false,
                map: None,
                reads: HashMap::new(),
                slots: HashMap::new(),
                pages,
                full: (config.block_size / PAGE) as usize,
                last_generation: 0,
                recovering: true,
                free,
                retired: VecDeque::new(),
                punch_holes: config.punch_holes,
                reclamation_failures: 0,
            })
        })();
        match initialized {
            Ok(state) => Ok(Self {
                inner: Arc::new(Inner {
                    indexes: Default::default(),
                    span_cache: Default::default(),
                    file: file_io::PositionedFile::new(file, config.direct_io),
                    path: path.to_owned(),
                    block_size: config.block_size,
                    state: Mutex::new(state),
                }),
                marking_valid: true,
            }),
            Err(primary) => Err(cleanup_creation(
                primary,
                InitialFile::Locked(file),
                created,
                remove,
            )),
        }
    }

    /// Registers the identities of one recovered object and keeps them live.
    /// Allocation remains disabled until every persistent object is registered.
    pub fn recover(&mut self, members: &[BlockMember]) -> Result<BlockGroup, BlockError> {
        self.check_marking()?;
        let result = HeldBlocks::new(members).and_then(|blocks| self.inner.hold(blocks));
        if result.is_err() {
            self.marking_valid = false;
        }
        result
    }

    pub(crate) fn recover_chain(
        &mut self,
        members: Vec<BlockMember>,
    ) -> Result<BlockGroup, BlockError> {
        self.check_marking()?;
        self.inner.hold(HeldBlocks::chain(members)?)
    }

    pub fn abort_marking(&mut self) {
        self.marking_valid = false;
    }

    pub(crate) fn check_marking(&self) -> Result<(), BlockError> {
        if !self.marking_valid {
            Err(BlockError::MarkingAborted)
        } else {
            Ok(())
        }
    }

    pub fn finish_marking(self) -> Result<BlockFile, BlockError> {
        self.check_marking()?;
        {
            let mut state = self.inner.lock();
            state.recovering = false;
            let State { slots, retired, .. } = &mut *state;
            for (&index, slot) in slots.iter_mut() {
                if let Slot::Unknown { leases } = *slot {
                    *slot = Slot::Pending { leases };
                    if leases == 0 {
                        retired.push_back(index);
                    }
                }
            }
            self.inner.reclaim_retired(&mut state);
        }
        Ok(BlockFile { inner: self.inner })
    }

    pub fn region(&self, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        self.inner.region(id, range)
    }

    pub fn sync(&self) -> Result<(), BlockError> {
        Ok(file_io::order_file_writes(self.inner.file.as_file())?)
    }

    pub fn snapshot(&self) -> BlockSnapshot {
        self.inner.snapshot()
    }

    pub fn maximum_capacity(&self, max_bytes: u64, budget: SpaceBudget) -> u64 {
        self.inner
            .maximum_capacity(&self.inner.lock(), max_bytes, budget)
    }
}

fn cleanup_creation(
    primary: BlockError,
    file: InitialFile,
    created: Option<CreatedEntry>,
    remove: impl FnOnce(&file_io::Directory, &std::ffi::OsStr, file_io::FileIdentity) -> io::Result<()>,
) -> BlockError {
    let Some(created) = created else {
        return primary;
    };
    let close = file.close().err();
    let removed = match created.identity {
        Some(identity) => {
            remove(&created.parent, &created.name, identity)
        }
        None => Err(io::Error::other(
            "created file identity unavailable; refusing removal",
        )),
    };
    let (remove, sync) = match removed {
        Ok(()) => (
            None,
            created
                .parent
                .sync()
                .err()
                .map(|source| file_io::DirectorySyncError::Flush {
                    source,
                    close_error: None,
                }),
        ),
        Err(error) => (Some(error), None),
    };
    if close.is_some() || remove.is_some() || sync.is_some() {
        BlockError::CreationCleanup {
            primary: Box::new(primary),
            cleanup: crate::io::CreationCleanupFailure {
                close,
                remove,
                sync,
            },
        }
    } else {
        primary
    }
}

/// Charged index data and cached span payloads, excluding cache bookkeeping.
pub struct CacheUsage {
    pub index_bytes: usize,
    pub span_bytes: Option<usize>,
}

impl BlockFile {
    pub fn cache_usage(&self) -> CacheUsage {
        CacheUsage {
            index_bytes: self.inner.indexes.bytes(),
            span_bytes: self.inner.span_cache.try_bytes(),
        }
    }

    /// In bitmap mode the durable allocator owns installed extents. Opening
    /// a descriptor only acquires read holds and never restarts marking.
    pub fn descriptor_source(&self) -> Result<UnmarkedBlockFile, BlockError> {
        if self.inner.lock().map.is_none() {
            return Err(BlockError::InvalidInput("descriptor requires bitmap allocation"));
        }
        Ok(UnmarkedBlockFile { inner: Arc::clone(&self.inner), marking_valid: true })
    }

    /// Stop cached file handles from changing the file after a lost commit
    /// acknowledgement. Only a new open can establish the selected map.
    pub fn fence(&self) {
        self.inner.lock().fenced = true;
    }

    pub fn verify_reservations(&self, ids: &[BlockId]) -> Result<(), BlockError> {
        let state = self.inner.lock();
        for id in ids {
            if !matches!(state.slots.get(&id.index),Some(Slot::Live{generation, leases:0,..}) if *generation==id.generation)
            {
                return Err(BlockError::StaleBlock(id.index));
            }
        }
        Ok(())
    }

    pub fn pages_in_use(&self, start: usize, end: usize) -> bool {
        let state = self.inner.lock();
        state.reads.keys().any(|&index| {
            let page = (index & PAGE_MASK) as usize;
            page < end && page + state.units(index) > start
        })
    }

    /// Called only after the metadata transaction has selected this allocation map.
    pub fn install_bitmap(&self, changes: Vec<(usize, Summary, Bitmap)>, ids: &[BlockId]) {
        let mut state = self.inner.lock();
        let map = state.map.as_mut().expect("managed file");
        for (n, s, b) in changes {
            map.install(n, s, b)
        }
        for id in ids {
            let end = id.start() + state.units(id.index);
            state
                .slots
                .remove(&id.index)
                .expect("reserved through commit");
            state.free.release(id.start(), end);
        }
        if state.slots.capacity() > 4096 && state.slots.len() < state.slots.capacity() / 4 {
            state.slots.shrink_to_fit();
        }
    }

    pub(crate) fn owns_group(&self, group: &BlockGroup) -> bool {
        Arc::ptr_eq(&self.inner, &group.0.inner)
    }

    pub fn block_size(&self) -> u64 {
        self.inner.block_size
    }

    fn allocate_with_policy(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
        raw_owner: bool,
        bytes: u64,
    ) -> Result<(BlockId, Protection), BlockError> {
        policy.validate()?;
        let mut state = self.inner.lock();
        self.inner.reclaim_retired(&mut state);
        if state.last_generation == MAX_GENERATION {
            return Err(BlockError::GenerationExhausted);
        }
        let pages = bytes.div_ceil(PAGE) as usize;
        if pages == 0 || pages > state.full || (state.map.is_some() && pages > SHARD_PAGES) {
            return Err(BlockError::InvalidInput("invalid extent size"));
        }
        // Do not restart a search at shard zero after each cache fill.
        // Fragmentation and concurrent reservations can defeat more candidate
        // summaries than the cache holds.
        let mut from = 0;
        loop {
            state.check_writable()?;
            match state.map.as_ref().map_or_else(
                || state.free.first(pages).map_or(Fit::Full, Fit::Found),
                |m| m.find(&state.free, pages, from),
            ) {
                Fit::Found(start) => {
                    let id = state.allocate(raw_owner, pages, start)?;
                    return Ok((id, state.protection()));
                }
                Fit::Full => self.inner.extend(&mut state, policy, budget)?,
                Fit::Load(n) => {
                    let map = state.map.as_ref().unwrap();
                    let (load, version) = (Arc::clone(&map.loader), map.version);
                    drop(state);
                    let result = load(n).map(|bits| (bits.summary(), bits));
                    state = self.inner.lock();
                    let map = state.map.as_mut().unwrap();
                    if version != map.version {
                        from = 0;
                        continue;
                    }
                    let (summary, bits) = result?;
                    if Some(&summary) != map.summaries.get(&n) {
                        return Err(BlockError::InvalidHeader);
                    }
                    map.remember(n, bits);
                    from = n * SHARD_PAGES;
                }
            }
        }
    }

    /// Allocates a block and returns a hold that will return it when dropped.
    pub fn allocate_owned(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<(BlockId, BlockGroup), BlockError> {
        self.allocate_owned_as(policy, budget, BlockKind::Metadata, self.block_size())
    }

    pub(crate) fn allocate_owned_as(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
        kind: BlockKind,
        bytes: u64,
    ) -> Result<(BlockId, BlockGroup), BlockError> {
        let (id, protection) = self.allocate_with_policy(policy, budget, false, bytes)?;
        let member = BlockMember { id, kind };
        Ok((id, self.inner.group(HeldBlocks::Single([member]), protection)))
    }

    pub(crate) fn hold_chain(&self, members: Vec<BlockMember>) -> Result<BlockGroup, BlockError> {
        self.inner.hold(HeldBlocks::chain(members)?)
    }

    /// Acquires every identity in one operation. Repeated IDs need only one hold.
    pub fn hold(&self, members: &[BlockMember]) -> Result<BlockGroup, BlockError> {
        if self.inner.lock().map.is_some() {
            return Err(BlockError::InvalidInput(
                "managed blocks require an object owner",
            ));
        }
        self.inner.hold(HeldBlocks::new(members)?)
    }

    pub fn region(&self, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        // A raw address has no SSTable lifetime. Managed I/O must enter
        // through a selected object or the writer holding the reservation.
        if self.inner.lock().map.is_some() {
            return Err(BlockError::InvalidBlock(id.index));
        }
        self.inner.region(id, range)
    }

    /// Truncate only a contiguous free suffix. Active owners and IO leases
    /// stay out of the free map until the last reference has gone away.
    pub fn trim_tail(&self, reserve: u64) -> Result<u64, BlockError> {
        let mut state = self.inner.lock();
        state.check_writable()?;
        self.inner.reclaim_retired(&mut state);
        let end = state.pages;
        let live = state.high() as u64 * PAGE;
        let Some(target) = live
            .saturating_add(reserve)
            .max(2 * self.block_size())
            .checked_next_multiple_of(self.block_size())
        else {
            return Ok(0);
        };
        if target >= end as u64 * PAGE {
            return Ok(0);
        }
        let file = self.inner.file.as_file();
        file.set_len(target)?;
        state.pages = (target / PAGE) as usize;
        let start = state.pages;
        assert!(state.free.take(start, end - start));
        file_io::order_file_writes(file)?;
        Ok((end - start) as u64 * PAGE)
    }

    pub fn sync(&self) -> Result<(), BlockError> {
        Ok(file_io::order_file_writes(self.inner.file.as_file())?)
    }

    pub fn snapshot(&self) -> BlockSnapshot {
        self.inner.snapshot()
    }

    /// Returns current capacity when filesystem capacity cannot be queried.
    pub fn maximum_capacity(&self, max_bytes: u64, budget: SpaceBudget) -> u64 {
        self.inner
            .maximum_capacity(&self.inner.lock(), max_bytes, budget)
    }

    pub fn used_percentage(
        &self,
        required_bytes: u64,
        max_bytes: u64,
        budget: SpaceBudget,
    ) -> Result<i64, BlockError> {
        let state = self.inner.lock();
        capacity::used_percentage(
            PAGE,
            state.pages as u64,
            // Allocation drains this queue before looking at free slots.
            state.available() as u64
                + state
                    .retired
                    .iter()
                    .map(|&index| state.units(index) as u64)
                    .sum::<u64>(),
            self.inner.maximum_capacity(&state, max_bytes, budget),
            required_bytes,
        )
    }

    pub fn check_usage(
        &self,
        required_bytes: u64,
        max_bytes: u64,
        budget: SpaceBudget,
        limit_percent: u8,
    ) -> Result<i64, BlockError> {
        if limit_percent > 100 {
            return Err(BlockError::InvalidInput("invalid datafile usage limit"));
        }
        let used = self.used_percentage(required_bytes, max_bytes, budget)?;
        if limit_percent != 100 && used >= i64::from(limit_percent) {
            return Err(BlockError::Exhausted);
        }
        Ok(used)
    }

    /// Explicit resizing is constrained by available space, not the automatic-growth maximum.
    pub fn resize(&self, size: FileSize, budget: SpaceBudget) -> Result<(), BlockError> {
        let mut state = self.inner.lock();
        let target = size.resolve(
            self.inner.block_size,
            self.inner.capacity(&state),
            file_io::space(&self.inner.path)?,
            budget,
        )?;
        self.inner
            .grow_with(&mut state, target, budget, extend_and_sync)
    }

    pub fn grow(&self, target_bytes: u64, budget: SpaceBudget) -> Result<(), BlockError> {
        self.grow_with(target_bytes, budget, extend_and_sync)
    }

    pub(crate) fn grow_with(
        &self,
        target_bytes: u64,
        budget: SpaceBudget,
        extend_and_sync: impl FnOnce(&File, Range<u64>) -> io::Result<()>,
    ) -> Result<(), BlockError> {
        let mut state = self.inner.lock();
        self.inner
            .grow_with(&mut state, target_bytes, budget, extend_and_sync)
    }
}

fn extend_and_sync(file: &File, range: Range<u64>) -> io::Result<()> {
    if !range.is_empty() {
        file_io::extend_file(file, range.end)?;
    }
    file_io::order_file_writes(file)
}

impl State {
    fn check_writable(&self) -> Result<(), BlockError> {
        if self.fenced {
            Err(BlockError::InvalidInput("file requires recovery"))
        } else {
            Ok(())
        }
    }
    fn available(&self) -> usize {
        self.free.pages - self.map.as_ref().map_or(0, |m| m.used)
    }
    fn high(&self) -> usize {
        self.free
            .tail(self.pages)
            .max(self.map.as_ref().map_or(1, Map::high))
    }

    fn units(&self, index: u64) -> usize {
        match index >> PAGE_BITS {
            0 => self.full,
            n => n as usize,
        }
    }

    fn prepare(&mut self, id: BlockId) -> Result<(), BlockError> {
        let pages = self.units(id.index);
        if pages > self.full || id.offset() / PAGE > (self.pages - pages) as u64 {
            return Err(BlockError::InvalidBlock(id.index));
        }
        if !self.slots.contains_key(&id.index) {
            if let Some(map) = &self.map {
                let base = id.start() / SHARD_PAGES;
                if id.generation == 0
                    || id.generation > self.last_generation
                    || map
                        .summaries
                        .get(&base)
                        .is_none_or(|s| id.start() % SHARD_PAGES + pages > s.high())
                {
                    return Err(BlockError::InvalidBlock(id.index));
                }
                return Ok(());
            }
            if !self.recovering {
                return Err(BlockError::NotAllocated(id.index));
            }
            if !self.free.take(id.start(), pages) {
                return Err(BlockError::InvalidBlock(id.index));
            }
            self.slots.insert(id.index, Slot::Unknown { leases: 0 });
        }
        Ok(())
    }
    fn allocate(
        &mut self,
        raw_owner: bool,
        pages: usize,
        start: usize,
    ) -> Result<BlockId, BlockError> {
        if self.last_generation == MAX_GENERATION {
            return Err(BlockError::GenerationExhausted);
        }

        let index = if pages == self.full {
            start as u64
        } else {
            if pages >= 4096 {
                return Err(BlockError::InvalidInput("extent too large"));
            }
            start as u64 | ((pages as u64) << PAGE_BITS)
        };
        assert!(self.free.take(start, pages));
        self.last_generation += 1;
        let generation = self.last_generation;
        self.slots.insert(
            index,
            Slot::Live {
                generation,
                raw_owner,
                owners: u32::from(!raw_owner),
                leases: 0,
                published_data: 0,
                published_metadata: 0,
            },
        );
        Ok(BlockId {
            index: index as u64,
            generation,
        })
    }

    fn protection(&self) -> Protection {
        if self.map.is_some() { Protection::Managed } else { Protection::Owned }
    }

    // Only committed bitmap extents use the read map. The caller has
    // already validated the block against this same locked state.
    fn pin_durable_read(&mut self, index: u64) -> bool {
        if self.map.is_none() || self.slots.contains_key(&index) {
            return false;
        }
        *self.reads.entry(index).or_default() += 1;
        true
    }

    fn release_read(&mut self, index: u64) {
        let n = self.reads.get_mut(&index).unwrap();
        *n -= 1;
        if *n == 0 {
            self.reads.remove(&index);
        }
    }

    fn check_hold(&mut self, id: BlockId) -> Result<(), BlockError> {
        self.prepare(id)?;
        if self.map.is_some() && !self.slots.contains_key(&id.index) {
            return Ok(());
        }
        let slot = self
            .slots
            .get(&id.index)
            .ok_or(BlockError::InvalidBlock(id.index))?;
        match slot {
            Slot::Live { generation, .. } if *generation != id.generation => {
                Err(BlockError::StaleBlock(id.index))
            }
            Slot::Live { owners, .. } if *owners == u32::MAX => {
                Err(BlockError::InvalidInput("too many block owners"))
            }
            Slot::Live { .. } | Slot::Unknown { .. } => Ok(()),
            _ => Err(BlockError::NotAllocated(id.index)),
        }
    }

    fn register(&mut self, id: BlockId, raw: bool) -> Result<(), BlockError> {
        self.check_hold(id)?;
        let Some(slot) = self.slots.get_mut(&id.index) else {
            return Ok(());
        };
        match slot {
            Slot::Unknown { leases } => {
                *slot = Slot::Live {
                    generation: id.generation,
                    raw_owner: raw,
                    owners: u32::from(!raw),
                    leases: *leases,
                    published_data: 0,
                    published_metadata: 0,
                };
                self.last_generation = self.last_generation.max(id.generation);
            }
            Slot::Live {
                raw_owner, owners, ..
            } => {
                *raw_owner |= raw;
                *owners += u32::from(!raw);
            }
            _ => unreachable!("checked block slot"),
        }
        Ok(())
    }

}

impl Slot {
    // The caller either reclaims a newly idle slot or queues it for maintenance.
    fn retire_if_unowned(&mut self, recovering: bool) -> bool {
        if let Self::Live {
            raw_owner: false,
            owners: 0,
            leases,
            ..
        } = *self
        {
            *self = if recovering {
                Self::Unknown { leases }
            } else {
                Self::Pending { leases }
            };
            !recovering && leases == 0
        } else {
            false
        }
    }
}

impl Inner {
    fn hold(self: &Arc<Self>, blocks: HeldBlocks) -> Result<BlockGroup, BlockError> {
        let protection = {
            let mut state = self.lock();
            for block in blocks.members() {
                state.check_hold(block.id)?;
            }
            for block in blocks.members() {
                state
                    .register(block.id, false)
                    .expect("validated block identities");
            }
            state.protection()
        };
        Ok(self.group(blocks, protection))
    }

    fn group(self: &Arc<Self>, blocks: HeldBlocks, protection: Protection) -> BlockGroup {
        BlockGroup(Arc::new(GroupHold {
            protection,
            inner: Arc::clone(self),
            blocks,
            published: AtomicBool::new(false),
        }))
    }

    fn capacity(&self, state: &State) -> u64 {
        state.pages as u64 * PAGE
    }

    fn maximum_capacity(&self, state: &State, max_bytes: u64, budget: SpaceBudget) -> u64 {
        let current = self.capacity(state);
        if max_bytes <= current {
            return current;
        }
        match file_io::space(&self.path) {
            Ok(space) => {
                capacity::maximum_capacity(current, self.block_size, max_bytes, space, budget)
            }
            Err(_) => current,
        }
    }

    fn extend(
        &self,
        state: &mut State,
        policy: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<(), BlockError> {
        let current = self.capacity(state);
        if self.maximum_capacity(state, policy.max_bytes, budget) <= current {
            return Err(BlockError::Exhausted);
        }
        let target = policy.target(current, self.block_size)?;
        self.grow_with(state, target, budget, extend_and_sync)
    }

    fn grow_with(
        &self,
        state: &mut State,
        target_bytes: u64,
        budget: SpaceBudget,
        extend_and_sync: impl FnOnce(&File, Range<u64>) -> io::Result<()>,
    ) -> Result<(), BlockError> {
        state.check_writable()?;
        block_count(target_bytes, self.block_size)?;
        let count = usize::try_from(target_bytes / PAGE).map_err(|_| BlockError::Exhausted)?;
        let old_count = state.pages;
        if count < old_count {
            return Err(BlockError::InvalidInput(
                "physical block file cannot shrink",
            ));
        }
        if count == old_count {
            return Ok(());
        }
        let actual_size = self.file.as_file().metadata()?.len();
        check_space(&self.path, target_bytes.saturating_sub(actual_size), budget)?;
        extend_and_sync(
            self.file.as_file(),
            actual_size.min(target_bytes)..target_bytes,
        )?;
        state.free.release(old_count, count);
        state.pages = count;
        Ok(())
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("physical block state poisoned")
    }

    fn region(self: &Arc<Self>, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        id.check_range(&range, self.block_size)?;
        let mut state = self.lock();
        state.prepare(id)?;
        let position = id.index;
        let durable = state.pin_durable_read(position);
        if !durable {
            let slot = state
                .slots
                .get_mut(&position)
                .ok_or(BlockError::InvalidBlock(id.index))?;
            let leases = match slot {
                Slot::Live {
                    generation, leases, ..
                } => {
                    if *generation != id.generation {
                        return Err(BlockError::StaleBlock(id.index));
                    }
                    leases
                }
                Slot::Unknown { leases } => leases,
                _ => return Err(BlockError::NotAllocated(id.index)),
            };
            *leases = leases
                .checked_add(1)
                .ok_or(BlockError::InvalidInput("too many region leases"))?;
        }
        Ok(BlockRegion {
            lease: RegionPin::Lease(Arc::new(RegionLease {
                durable,
                cacheable: durable || state.map.is_none(),
                inner: Arc::clone(self),
                index: position,
            })),
            start: id.offset() + range.start,
            length: range.end - range.start,
        })
    }

    fn reclaim(&self, state: &mut State, index: u64) -> Option<io::Error> {
        assert!(matches!(state.slots[&index], Slot::Pending { leases: 0 }));
        let page = (index & PAGE_MASK) as usize;
        let end = page + state.units(index);
        let mut failure = None;
        if state.punch_holes {
            let start = page as u64 * PAGE;
            match allocate(
                self.file.as_file(),
                start..end as u64 * PAGE,
                Allocation::PunchHole,
            ) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                    state.punch_holes = false
                }
                Err(error) => {
                    state.reclamation_failures = state.reclamation_failures.saturating_add(1);
                    failure = Some(error);
                }
            }
        }
        state.slots.remove(&index);
        // Long-lived files may shrink by orders of magnitude. Keep headroom
        // for new allocations without retaining the peak table indefinitely.
        if state.slots.capacity() > 4096 && state.slots.len() < state.slots.capacity() / 4 {
            state.slots.shrink_to(state.slots.len().saturating_mul(2));
        }
        state.free.release(page, end);
        failure
    }

    fn reclaim_retired(&self, state: &mut State) {
        while let Some(index) = state.retired.pop_front() {
            self.reclaim(state, index);
        }
    }

    fn snapshot(&self) -> BlockSnapshot {
        let state = self.lock();
        let mut pending_release_blocks = 0;
        let mut published_data_blocks = 0;
        let mut published_metadata_blocks = 0;
        for (&index, slot) in &state.slots {
            let n = state.units(index) as u64;
            match slot {
                Slot::Pending { .. } => pending_release_blocks += n,
                Slot::Live { published_data, .. } if *published_data != 0 => {
                    published_data_blocks += n
                }
                Slot::Live {
                    published_metadata, ..
                } if *published_metadata != 0 => published_metadata_blocks += n,
                _ => {}
            }
        }
        BlockSnapshot {
            block_size: PAGE,
            capacity: self.capacity(&state),
            total_blocks: state.pages as u64,
            free_blocks: state.available() as u64,
            reclamation_failures: state.reclamation_failures,
            pending_release_blocks,
            published_data_blocks,
            published_metadata_blocks,
        }
    }
}

impl BlockRegion {
    /// A provisional allocation must have no leases when it is published.
    /// Only the durable map (or a file without one) permits a long-lived pin.
    pub(crate) fn cacheable(&self) -> bool {
        match &self.lease {
            RegionPin::Lease(lease) => lease.cacheable,
            RegionPin::Group(_) => true,
        }
    }

    /// Buffered reads can address individual bytes. Direct reads require aligned
    /// offsets, lengths and destination buffers.
    pub(crate) fn read_alignment(&self) -> usize {
        if self.lease.inner().file.direct_io() { HEADER_PAGE_SIZE } else { 1 }
    }

    pub(crate) fn span_cache(&self) -> &super::span_cache::SpanCache {
        &self.lease.inner().span_cache
    }

    pub(crate) fn lease_bytes(&self) -> usize {
        match self.lease {
            RegionPin::Lease(_) => size_of::<RegionLease>() + 2 * size_of::<usize>(),
            RegionPin::Group(_) => size_of::<GroupHold>() + 2 * size_of::<usize>(),
        }
    }

    pub(crate) fn file_region(&self) -> (Arc<ExclusiveFile>, u64, u64) {
        (Arc::clone(self.lease.inner().file.owner()), self.start, self.length)
    }

    /// Narrows this region without acquiring another physical block lease.
    pub fn subregion(&self, relative: Range<u64>) -> Result<Self, BlockError> {
        if relative.start > relative.end || relative.end > self.length {
            return Err(BlockError::InvalidInput("range exceeds parent region"));
        }
        let start = self
            .start
            .checked_add(relative.start)
            .ok_or(BlockError::InvalidInput("region offset overflow"))?;
        Ok(Self {
            lease: self.lease.clone(),
            start,
            length: relative.end - relative.start,
        })
    }

    pub fn len(&self) -> u64 {
        self.length
    }

    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    fn offset(&self, offset: u64, length: usize) -> io::Result<u64> {
        if offset
            .checked_add(length as u64)
            .is_none_or(|end| end > self.length)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "I/O exceeds physical block region",
            ));
        }
        Ok(self.start + offset)
    }

    pub fn read_at(&self, bytes: &mut [u8], offset: u64) -> Transfer {
        match self.offset(offset, bytes.len()) {
            Ok(offset) => {
                let transfer = self.lease.inner().file.read_up_to_at(bytes, offset);
                if transfer.bytes != 0 {
                    let pages = ((offset % 8192) + transfer.bytes as u64).div_ceil(8192);
                    BLOCK_READS.with(|n| n.set(n.get().wrapping_add(pages)));
                }
                transfer
            }
            Err(error) => Transfer {
                bytes: 0,
                result: Err(error),
            },
        }
    }

    pub fn write_at(&self, bytes: &[u8], offset: u64) -> Transfer {
        match self.offset(offset, bytes.len()) {
            Ok(offset) => file_io::write_fully_at(self.lease.inner().file.as_file(), bytes, offset),
            Err(error) => Transfer {
                bytes: 0,
                result: Err(error),
            },
        }
    }
}

thread_local! {
    static BLOCK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Cumulative 8 KiB page accesses through block regions on the calling
/// thread. Subtract snapshots around synchronous execution to exclude
/// concurrent requests, writes, and maintenance work.
pub fn thread_block_reads() -> u64 {
    BLOCK_READS.with(std::cell::Cell::get)
}

impl Drop for RegionLease {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        if self.durable {
            state.release_read(self.index);
            return;
        }
        match state.slots.get_mut(&self.index).unwrap() {
            Slot::Live { leases, .. } | Slot::Unknown { leases } => *leases -= 1,
            Slot::Pending { leases } => {
                *leases -= 1;
                if *leases == 0 {
                    state.retired.push_back(self.index);
                }
            }
        }
    }
}

impl BlockGroup {
    pub(crate) fn source(&self) -> UnmarkedBlockFile {
        UnmarkedBlockFile {
            inner: Arc::clone(&self.0.inner),
            marking_valid: true,
        }
    }

    pub(crate) fn pin_read(&self, member: BlockMember) -> Result<Self, BlockError> {
        let inner = &self.0.inner;
        let id = member.id;
        let mut state = inner.lock();
        state.register(id, false)?;
        let protection = if state.pin_durable_read(id.index) {
            Protection::DurableRead(id.index)
        } else {
            state.protection()
        };
        drop(state);
        Ok(inner.group(HeldBlocks::Single([member]), protection))
    }

    pub(crate) fn pin_slice(&self, members: &[BlockMember]) -> Result<Self, BlockError> {
        if let [one] = members {
            return self.0.inner.hold(HeldBlocks::Single([*one]));
        }
        self.pin_chain(members.to_vec())
    }

    pub(crate) fn pin_chain(&self, members: Vec<BlockMember>) -> Result<Self, BlockError> {
        self.0.inner.hold(HeldBlocks::chain(members)?)
    }

    pub(crate) fn same_file(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.inner, &other.0.inner)
    }

    pub(crate) fn members(&self) -> &[BlockMember] {
        self.0.blocks.members()
    }

    pub(crate) fn block_size(&self) -> usize {
        self.0.inner.block_size as usize
    }

    pub(crate) fn region(&self, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        if matches!(self.0.protection, Protection::Managed)
            || !matches!(self.members(), [member] if member.id == id)
        {
            return self.0.inner.region(id, range);
        }
        id.check_range(&range, self.0.inner.block_size)?;
        Ok(BlockRegion {
            lease: RegionPin::Group(self.clone()),
            start: id.offset() + range.start,
            length: range.end - range.start,
        })
    }

    /// Marks a group's current durable publication. Old readers can keep the
    /// same blocks alive after the publication is replaced.
    pub fn set_published(&self, published: bool) {
        let mut state = self.0.inner.lock();
        self.0.set_published(&mut state, published);
    }
}

impl GroupHold {
    fn set_published(&self, state: &mut State, published: bool) {
        if state.map.is_some() || self.published.swap(published, Ordering::Relaxed) == published {
            return;
        }
        for block in self.blocks.members() {
            let Slot::Live {
                published_data,
                published_metadata,
                ..
            } = state.slots.get_mut(&block.id.index).unwrap()
            else {
                unreachable!("published group owns its blocks");
            };
            let counter = match block.kind {
                BlockKind::Data => published_data,
                BlockKind::Metadata => published_metadata,
            };
            if published {
                *counter += 1;
            } else {
                *counter -= 1;
            }
        }
    }
}

impl Drop for GroupHold {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        if let Protection::DurableRead(index) = self.protection {
            state.release_read(index);
            return;
        }
        self.set_published(&mut state, false);
        let recovering = state.recovering;
        for block in self.blocks.members() {
            let position = block.id.index;
            if state.map.is_some()
                && !matches!(state.slots.get(&position),Some(Slot::Live{generation,..}) if *generation==block.id.generation())
            {
                continue;
            }
            let slot = state.slots.get_mut(&position).unwrap();
            let Slot::Live { owners, .. } = slot else {
                unreachable!("group owns its blocks");
            };
            *owners -= 1;
            if slot.retire_if_unowned(recovering) {
                state.retired.push_back(position);
            }
        }
    }
}

impl BlockGroup {
    pub(super) fn charge(
        &self,
        bytes: usize,
        limit: usize,
        admission: super::index_budget::Admission,
    ) -> Option<super::IndexCharge> {
        self.0.inner.indexes.reserve(bytes, limit, admission)
    }
}

impl BlockFile {
    /// A sparse file is worth evacuating only if holes below the live end
    /// could absorb the suffix. Keep spare space to avoid resize oscillation.
    pub fn evacuation_boundary(&self, reserve: u64) -> Option<u64> {
        let state = self.inner.lock();
        let used = (state.pages - state.available()) as u64 * PAGE;
        let high = state.high() as u64 * PAGE;
        let holes = high - used;
        (holes >= reserve && holes >= high / 3 && holes >= 2 * self.block_size())
            .then_some(used + holes / 2)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn concurrent_region_reads_follow_the_locked_inode_after_rename() -> Result<(), BlockError> {
        let dir = std::env::temp_dir().join(format!("block-rename-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("blocks");
        let moved = dir.join("renamed");
        let file = UnmarkedBlockFile::open(
            &path,
            BlockConfig {
                block_size: 16384,
                initial_size: FileSize::Bytes(32768),
                direct_io: false,
                punch_holes: false,
            },
            SpaceBudget::default(),
            file_io::DirectoryDurability::Required,
            &mut Default::default(),
        )?
        .finish_marking()?;
        let (id, hold) = file.allocate_owned(
            GrowthPolicy { max_bytes: 32768, next_bytes: 0 },
            SpaceBudget::default(),
        )?;
        let region = file.region(id, 0..4096)?;
        std::fs::rename(&path, &moved)?;
        std::fs::write(&path, [0; 32768])?;
        for byte in [17, 42] {
            let write = region.write_at(&[byte; 4096], 0);
            write.result?;
            assert_eq!(write.bytes, 4096);
            std::thread::scope(|scope| {
                for offset in 0..16 {
                    let region = &region;
                    scope.spawn(move || {
                        let mut buf = [0; 128];
                        let read = region.read_at(&mut buf, offset * 128);
                        read.result.unwrap();
                        assert_eq!(read.bytes, buf.len());
                        assert_eq!(buf, [byte; 128]);
                    });
                }
            });
        }
        drop((file, hold));
        let other = std::fs::File::open(&moved)?;
        assert!(matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(region);
        other.try_lock().unwrap();
        drop(other);
        std::fs::remove_file(path)?;
        std::fs::remove_file(moved)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn a_reader_protects_published_pages_until_its_last_view_is_gone() -> Result<(), BlockError> {
        use crate::io::bitmap::Bitmap;

        let dir = std::env::temp_dir().join(format!("storage-lease-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("blocks");
        let mut source = UnmarkedBlockFile::open(
            &path,
            BlockConfig {
                block_size: 16384,
                initial_size: FileSize::Bytes(32768),
                direct_io: false,
                punch_holes: false,
            },
            SpaceBudget::default(),
            file_io::DirectoryDurability::Required,
            &mut Default::default(),
        )?;
        source.use_bitmap(0, Default::default(), |_| unreachable!())?;
        let file = source.finish_marking()?;
        let (id, owner) = file.allocate_owned(
            GrowthPolicy { max_bytes: 32768, next_bytes: 0 },
            SpaceBudget::default(),
        )?;
        let pending = owner.region(id, 0..4096)?;
        assert!(!pending.cacheable());
        assert!(file.verify_reservations(&[id]).is_err());
        let write = pending.write_at(&[42; 4096], 0);
        write.result?;
        assert_eq!(write.bytes, 4096);
        drop(pending);
        file.verify_reservations(&[id])?;
        let start = id.start();
        let end = start + 4;
        let mut bits = Bitmap::empty();
        bits.change(start, end, true)?;
        file.install_bitmap(vec![(0, bits.summary(), bits)], &[id]);
        assert!(!file.pages_in_use(start, end));

        let reader = owner.pin_read(BlockMember { id, kind: BlockKind::Data })?;
        assert!(file.pages_in_use(start, end));
        let view = reader.region(id, 0..4096)?;
        assert!(view.cacheable());
        assert!(reader.region(id, 0..16385).is_err());
        let child = view.subregion(0..512)?;
        drop((view, reader, owner));
        assert!(file.pages_in_use(start, end));
        let mut data = [0; 512];
        let read = child.read_at(&mut data, 0);
        read.result?;
        assert_eq!(read.bytes, data.len());
        assert_eq!(data, [42; 512]);
        drop(child);
        assert!(!file.pages_in_use(start, end));
        drop(file);
        std::fs::remove_file(path)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }
}
