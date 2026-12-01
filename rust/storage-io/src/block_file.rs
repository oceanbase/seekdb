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

use crate::{
    capacity, encode_block_header, validate_block_header, BlockError, FileSize, GrowthPolicy,
    HEADER_PAGE_SIZE,
};
use file_io::{allocate, AlignedBuffer, Allocation, ExclusiveFile, Transfer};
use std::collections::VecDeque;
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
        if index == 0 || index > i64::MAX as u64 {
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

    fn position(self) -> Result<usize, BlockError> {
        usize::try_from(self.index).map_err(|_| BlockError::InvalidBlock(self.index))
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

#[derive(Debug)]
pub enum ReleaseOutcome {
    Pending,
    Reusable {
        reclamation_error: Option<io::Error>,
    },
}

enum Slot {
    Header,
    Unknown { leases: u32 },
    Live {
        generation: u64,
        raw_owner: bool,
        owners: u32,
        legacy: u32,
        leases: u32,
        published_data: u32,
        published_metadata: u32,
        last_write_us: i64,
    },
    Pending { leases: u32 },
    Free,
}

struct State {
    slots: Vec<Slot>,
    last_generation: u64,
    recovering: bool,
    free: VecDeque<usize>,
    retired: VecDeque<usize>,
    punch_holes: bool,
    reclamation_failures: u64,
}

struct Inner {
    file: Arc<ExclusiveFile>,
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

struct GroupHold {
    inner: Arc<Inner>,
    blocks: HeldBlocks,
    published: AtomicBool,
}

enum HeldBlocks {
    Single([BlockMember; 1]),
    Many(Vec<BlockMember>),
}

impl HeldBlocks {
    fn new(members: &[BlockMember]) -> Result<Self, BlockError> {
        if let [member] = members {
            return Ok(Self::Single([*member]));
        }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(members.len())?;
        blocks.extend_from_slice(members);
        // Prefer the data classification if an identity is used in both roles.
        blocks.sort_unstable_by_key(|block| {
            (block.id.index, block.id.generation, std::cmp::Reverse(block.kind))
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
    inner: Arc<Inner>,
    index: usize,
    #[cfg(any(test, feature = "ownership-test-support"))]
    drop_witness: crate::drop_witness::DropRegistration,
}

/// Keeps a block unavailable for reuse until all regions sharing its lease retire.
#[derive(Clone)]
pub struct BlockRegion {
    lease: Arc<RegionLease>,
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
            config,
            budget,
            durability,
            summary,
            file_io::extend_file,
            |parent, name, identity| parent.remove_created_file(name, identity),
        )
    }

    pub(crate) fn open_with(
        path: &Path,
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
        crate::header::check_block_size(config.block_size)?;
        let parent_path = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let (file, mut created, initial_size) = match file_io::open_read_write(path, config.direct_io) {
            Ok(file) => (file, None, 0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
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
            #[cfg(test)]
            creation_fault(CreationStage::Claim)?;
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
                #[cfg(test)]
                creation_fault(CreationStage::FileSync)?;
                file.as_file().sync_all()?;
                #[cfg(test)]
                if let Some(source) =
                    CREATION_FAULT.with(|slot| slot.borrow_mut().directory_sync.take())
                {
                    return Err(BlockError::DirectorySync {
                        path: parent_path.to_owned(),
                        source,
                    });
                }
                durability
                    .sync_directory(parent_path, summary)
                    .map_err(|source| BlockError::DirectorySync {
                        path: parent_path.to_owned(),
                        source,
                    })?;
            } else {
                let read = file_io::read_up_to_at(file.as_file(), page.as_mut_slice(), 0);
                read.result?;
                if read.bytes != HEADER_PAGE_SIZE {
                    return Err(BlockError::InvalidHeader);
                }
                validate_block_header(config.block_size, page.as_slice())?;
            }
            #[cfg(test)]
            creation_fault(CreationStage::StateAllocation)?;
            let count = block_count(file.as_file().metadata()?.len(), config.block_size)?;
            let mut slots = Vec::new();
            let mut free = VecDeque::new();
            let mut retired = VecDeque::new();
            slots.try_reserve_exact(count)?;
            free.try_reserve_exact(count)?;
            retired.try_reserve_exact(count)?;
            slots.push(Slot::Header);
            slots.resize_with(count, || Slot::Unknown { leases: 0 });
            Ok(State {
                slots,
                last_generation: 0,
                recovering: true,
                free,
                retired,
                punch_holes: config.punch_holes,
                reclamation_failures: 0,
            })
        })();
        match initialized {
            Ok(state) => Ok(Self {
                inner: Arc::new(Inner {
                    file: Arc::new(file),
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

    pub fn mark(&mut self, used: &[BlockId]) -> Result<(), BlockError> {
        self.check_marking()?;
        let mut state = self.inner.lock();
        for &id in used {
            if let Err(error) = state.register(id, true) {
                self.marking_valid = false;
                return Err(error);
            }
        }
        Ok(())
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

    #[cfg(feature = "cxx")]
    pub(crate) fn retain_legacy(&mut self, id: BlockId) -> Result<(), BlockError> {
        self.check_marking()?;
        self.inner.retain_legacy(id)
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn release_legacy(&self, id: BlockId) -> Result<(), BlockError> {
        self.inner.release_legacy(id)
    }

    pub fn abort_marking(&mut self) {
        self.marking_valid = false;
    }

    pub fn restart_marking(&mut self) {
        let mut state = self.inner.lock();
        for slot in &mut state.slots {
            if let Slot::Live { raw_owner, .. } = slot {
                *raw_owner = false;
                slot.retire_if_unowned(true);
            }
        }
        self.marking_valid = true;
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
            for index in 1..state.slots.len() {
                if let Slot::Unknown { leases } = state.slots[index] {
                    state.slots[index] = Slot::Pending { leases };
                    if leases == 0 {
                        self.inner.reclaim(&mut state, index);
                    }
                }
            }
        }
        Ok(BlockFile { inner: self.inner })
    }

    pub fn region(&self, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        self.inner.region(id, range)
    }

    pub fn sync(&self) -> Result<(), BlockError> {
        Ok(self.inner.file.as_file().sync_all()?)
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
    #[cfg(test)]
    let close = CREATION_FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.closes += 1;
        slot.close
            .take()
            .map(io::Error::from_raw_os_error)
            .or(close)
    });
    let removed = match created.identity {
        Some(identity) => {
            #[cfg(test)]
            if let Some(code) = CREATION_FAULT.with(|slot| slot.borrow_mut().remove.take()) {
                return BlockError::CreationCleanup {
                    primary: Box::new(primary),
                    cleanup: crate::CreationCleanupFailure {
                        close,
                        remove: Some(io::Error::from_raw_os_error(code)),
                        sync: None,
                    },
                };
            }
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
    #[cfg(test)]
    let sync = if remove.is_none() {
        CREATION_FAULT
            .with(|slot| slot.borrow_mut().sync.take())
            .map(|code| file_io::DirectorySyncError::Flush {
                source: io::Error::from_raw_os_error(code),
                close_error: None,
            })
            .or(sync)
    } else {
        sync
    };
    if close.is_some() || remove.is_some() || sync.is_some() {
        BlockError::CreationCleanup {
            primary: Box::new(primary),
            cleanup: crate::CreationCleanupFailure {
                close,
                remove,
                sync,
            },
        }
    } else {
        primary
    }
}

impl BlockFile {
    pub fn allocate(&self) -> Result<BlockId, BlockError> {
        let mut state = self.inner.lock();
        self.inner.reclaim_retired(&mut state);
        state.allocate(true)
    }

    /// Allocates one block, growing the file when reusable blocks are exhausted.
    /// The supplied policy is fixed for this operation; later calls may use a new one.
    pub fn allocate_with_growth(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<BlockId, BlockError> {
        self.allocate_with_policy(policy, budget, true)
    }

    fn allocate_with_policy(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
        raw_owner: bool,
    ) -> Result<BlockId, BlockError> {
        policy.validate()?;
        let mut state = self.inner.lock();
        self.inner.reclaim_retired(&mut state);
        if state.last_generation == MAX_GENERATION {
            return Err(BlockError::GenerationExhausted);
        }
        if state.free.is_empty() {
            self.inner.extend(&mut state, policy, budget)?;
        }
        state.allocate(raw_owner)
    }

    /// Allocates a block and returns a hold that will return it when dropped.
    pub fn allocate_owned(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<(BlockId, BlockGroup), BlockError> {
        let id = self.allocate_with_policy(policy, budget, false)?;
        let member = BlockMember { id, kind: BlockKind::Metadata };
        Ok((id, self.inner.group(HeldBlocks::Single([member]))))
    }

    /// Acquires every identity in one operation. Repeated IDs need only one hold.
    pub fn hold(&self, members: &[BlockMember]) -> Result<BlockGroup, BlockError> {
        self.inner.hold(HeldBlocks::new(members)?)
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn retain_legacy(&self, id: BlockId) -> Result<(), BlockError> {
        self.inner.retain_legacy(id)
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn release_legacy(&self, id: BlockId) -> Result<(), BlockError> {
        self.inner.release_legacy(id)
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn is_live(&self, id: BlockId) -> bool {
        self.inner.lock().allocated_mut(id).is_ok()
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn inspect(
        &self,
        start: u64,
        end: u64,
        written_before: i64,
        mut visit: impl FnMut(BlockId),
    ) {
        let state = self.inner.lock();
        let end = end.min(state.slots.len() as u64);
        for index in start..end {
            if let Slot::Live { generation, last_write_us, .. } = state.slots[index as usize] {
                if last_write_us < written_before {
                    visit(BlockId { index, generation });
                }
            }
        }
    }

    #[cfg(feature = "cxx")]
    pub(crate) fn writable_region(
        &self,
        id: BlockId,
        range: Range<u64>,
    ) -> Result<BlockRegion, BlockError> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_micros().min(i64::MAX as u128) as i64);
        self.inner.region_at(id, range, Some(now))
    }

    /// Uses the caller's existing maintenance schedule; no worker is created.
    pub fn extend_if_needed(
        &self,
        policy: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<(), BlockError> {
        policy.validate()?;
        let mut state = self.inner.lock();
        self.inner.reclaim_retired(&mut state);
        if policy.needs_growth(state.slots.len() as u64, state.free.len() as u64) {
            self.inner.extend(&mut state, policy, budget)?;
        }
        Ok(())
    }

    pub fn allocate_many(&self, count: usize) -> Result<Vec<BlockId>, BlockError> {
        let mut state = self.inner.lock();
        self.inner.reclaim_retired(&mut state);
        let count = count.min(state.free.len());
        if count as u64 > MAX_GENERATION - state.last_generation {
            return Err(BlockError::GenerationExhausted);
        }
        let mut result = Vec::new();
        result.try_reserve_exact(count)?;
        for _ in 0..count {
            result.push(state.allocate(true)?);
        }
        Ok(result)
    }

    pub fn release(&self, id: BlockId) -> Result<ReleaseOutcome, BlockError> {
        let mut state = self.inner.lock();
        let slot = state.allocated_mut(id)?;
        let Slot::Live { raw_owner, .. } = slot else {
            unreachable!("validated block slot");
        };
        if !*raw_owner {
            return Err(BlockError::NotAllocated(id.index));
        }
        *raw_owner = false;
        if slot.retire_if_unowned(false) {
            let position = id.index as usize;
            let reclamation_error = self.inner.reclaim(&mut state, position);
            Ok(ReleaseOutcome::Reusable { reclamation_error })
        } else {
            Ok(ReleaseOutcome::Pending)
        }
    }

    pub fn reclaim_released(&self) {
        self.inner.reclaim_retired(&mut self.inner.lock());
    }

    pub fn region(&self, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        self.inner.region(id, range)
    }

    pub fn sync(&self) -> Result<(), BlockError> {
        Ok(self.inner.file.as_file().sync_all()?)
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
            self.inner.block_size,
            state.slots.len() as u64,
            state.free.len() as u64,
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
    file.sync_all()
}

impl State {
    fn allocate(&mut self, raw_owner: bool) -> Result<BlockId, BlockError> {
        if self.last_generation == MAX_GENERATION {
            return Err(BlockError::GenerationExhausted);
        }
        let index = self.free.pop_front().ok_or(BlockError::Exhausted)?;
        self.last_generation += 1;
        let generation = self.last_generation;
        self.slots[index] = Slot::Live {
            generation,
            raw_owner,
            owners: u32::from(!raw_owner),
            legacy: 0,
            leases: 0,
            published_data: 0,
            published_metadata: 0,
            last_write_us: i64::MAX,
        };
        Ok(BlockId {
            index: index as u64,
            generation,
        })
    }

    fn check_hold(&self, id: BlockId) -> Result<(), BlockError> {
        let slot = self.slots.get(id.position()?)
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
        let slot = &mut self.slots[id.index as usize];
        match slot {
            Slot::Unknown { leases } => {
                *slot = Slot::Live {
                    generation: id.generation,
                    raw_owner: raw,
                    owners: u32::from(!raw),
                    legacy: 0,
                    leases: *leases,
                    published_data: 0,
                    published_metadata: 0,
                    last_write_us: 0,
                };
                self.last_generation = self.last_generation.max(id.generation);
            }
            Slot::Live { raw_owner, owners, .. } => {
                *raw_owner |= raw;
                *owners += u32::from(!raw);
            }
            _ => unreachable!("checked block slot"),
        }
        Ok(())
    }

    fn allocated_mut(&mut self, id: BlockId) -> Result<&mut Slot, BlockError> {
        let slot = self.slots.get_mut(id.position()?)
            .ok_or(BlockError::InvalidBlock(id.index))?;
        match slot {
            Slot::Live { generation, .. } if *generation == id.generation => Ok(slot),
            Slot::Live { .. } => Err(BlockError::StaleBlock(id.index)),
            _ => Err(BlockError::NotAllocated(id.index)),
        }
    }

}

impl Slot {
    // The caller either reclaims a newly idle slot or queues it for maintenance.
    fn retire_if_unowned(&mut self, recovering: bool) -> bool {
        if let Self::Live { raw_owner: false, owners: 0, legacy: 0, leases, .. } = *self {
            *self = if recovering { Self::Unknown { leases } } else { Self::Pending { leases } };
            !recovering && leases == 0
        } else {
            false
        }
    }
}

impl Inner {
    #[cfg(feature = "cxx")]
    fn retain_legacy(&self, id: BlockId) -> Result<(), BlockError> {
        let mut state = self.lock();
        if state.recovering && matches!(state.slots.get(id.position()?), Some(Slot::Unknown { .. })) {
            state.register(id, false)?;
            let Slot::Live { owners, legacy, .. } = &mut state.slots[id.index as usize] else {
                unreachable!("registered block slot");
            };
            *owners = 0;
            *legacy = 1;
        } else {
            let Slot::Live { legacy, .. } = state.allocated_mut(id)? else {
                unreachable!("validated block slot");
            };
            *legacy = legacy.checked_add(1)
                .ok_or(BlockError::InvalidInput("too many legacy block owners"))?;
        }
        Ok(())
    }

    #[cfg(feature = "cxx")]
    fn release_legacy(&self, id: BlockId) -> Result<(), BlockError> {
        let mut state = self.lock();
        let recovering = state.recovering;
        let slot = state.allocated_mut(id)?;
        let Slot::Live { legacy, .. } = slot else {
            unreachable!("validated block slot");
        };
        *legacy = legacy.checked_sub(1).ok_or(BlockError::NotAllocated(id.index))?;
        if slot.retire_if_unowned(recovering) {
            state.retired.push_back(id.index as usize);
        }
        Ok(())
    }

    fn hold(self: &Arc<Self>, blocks: HeldBlocks) -> Result<BlockGroup, BlockError> {
        {
            let mut state = self.lock();
            for block in blocks.members() {
                state.check_hold(block.id)?;
            }
            for block in blocks.members() {
                state.register(block.id, false).expect("validated block identities");
            }
        }
        Ok(self.group(blocks))
    }

    fn group(self: &Arc<Self>, blocks: HeldBlocks) -> BlockGroup {
        BlockGroup(Arc::new(GroupHold {
            inner: Arc::clone(self),
            blocks,
            published: AtomicBool::new(false),
        }))
    }

    fn capacity(&self, state: &State) -> u64 {
        state.slots.len() as u64 * self.block_size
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
        let count = block_count(target_bytes, self.block_size)?;
        let old_count = state.slots.len();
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
        state.slots.try_reserve_exact(count - old_count)?;
        let free_capacity = count - state.free.len();
        state.free.try_reserve(free_capacity)?;
        let retired_capacity = count - state.retired.len();
        state.retired.try_reserve(retired_capacity)?;
        extend_and_sync(
            self.file.as_file(),
            actual_size.min(target_bytes)..target_bytes,
        )?;
        state.slots.resize_with(count, || Slot::Free);
        state.free.extend(old_count..count);
        Ok(())
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("physical block state poisoned")
    }

    fn region(self: &Arc<Self>, id: BlockId, range: Range<u64>) -> Result<BlockRegion, BlockError> {
        self.region_at(id, range, None)
    }

    fn region_at(
        self: &Arc<Self>,
        id: BlockId,
        range: Range<u64>,
        write_us: Option<i64>,
    ) -> Result<BlockRegion, BlockError> {
        if range.start > range.end || range.end > self.block_size {
            return Err(BlockError::InvalidInput("range exceeds physical block"));
        }
        let mut state = self.lock();
        let position = id.position()?;
        let slot = state
            .slots
            .get_mut(position)
            .ok_or(BlockError::InvalidBlock(id.index))?;
        let leases = match slot {
            Slot::Live { generation, leases, last_write_us, .. } => {
                if *generation != id.generation {
                    return Err(BlockError::StaleBlock(id.index));
                }
                if let Some(time) = write_us {
                    *last_write_us = time;
                }
                leases
            }
            Slot::Unknown { leases } => leases,
            _ => return Err(BlockError::NotAllocated(id.index)),
        };
        *leases = leases.checked_add(1)
            .ok_or(BlockError::InvalidInput("too many region leases"))?;
        Ok(BlockRegion {
            lease: Arc::new(RegionLease {
                inner: Arc::clone(self),
                index: position,
                #[cfg(any(test, feature = "ownership-test-support"))]
                drop_witness: crate::drop_witness::DropRegistration::default(),
            }),
            start: id.index * self.block_size + range.start,
            length: range.end - range.start,
        })
    }

    fn reclaim(&self, state: &mut State, index: usize) -> Option<io::Error> {
        assert!(matches!(state.slots[index], Slot::Pending { leases: 0 }));
        let mut failure = None;
        if state.punch_holes {
            let start = index as u64 * self.block_size;
            match allocate(
                self.file.as_file(),
                start..start + self.block_size,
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
        state.slots[index] = Slot::Free;
        state.free.push_back(index);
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
        for slot in &state.slots {
            match slot {
                Slot::Pending { .. } => pending_release_blocks += 1,
                Slot::Live { published_data, .. } if *published_data != 0 => published_data_blocks += 1,
                Slot::Live { published_metadata, .. } if *published_metadata != 0 => published_metadata_blocks += 1,
                _ => {}
            }
        }
        BlockSnapshot {
            block_size: self.block_size,
            capacity: self.capacity(&state),
            total_blocks: state.slots.len() as u64,
            free_blocks: state.free.len() as u64,
            reclamation_failures: state.reclamation_failures,
            pending_release_blocks,
            published_data_blocks,
            published_metadata_blocks,
        }
    }
}

impl BlockRegion {
    #[cfg(any(test, feature = "ownership-test-support"))]
    pub(crate) fn watch_final_lease(&self) -> io::Result<crate::DropWitness> {
        self.lease.drop_witness.watch()
    }

    pub(crate) fn file_region(&self) -> (Arc<ExclusiveFile>, u64, u64) {
        (Arc::clone(&self.lease.inner.file), self.start, self.length)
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
            lease: Arc::clone(&self.lease),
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
            Ok(offset) => file_io::read_up_to_at(self.lease.inner.file.as_file(), bytes, offset),
            Err(error) => Transfer {
                bytes: 0,
                result: Err(error),
            },
        }
    }

    pub fn write_at(&self, bytes: &[u8], offset: u64) -> Transfer {
        match self.offset(offset, bytes.len()) {
            Ok(offset) => file_io::write_fully_at(self.lease.inner.file.as_file(), bytes, offset),
            Err(error) => Transfer {
                bytes: 0,
                result: Err(error),
            },
        }
    }
}

impl Drop for RegionLease {
    fn drop(&mut self) {
        #[cfg(any(test, feature = "ownership-test-support"))]
        let _witness = self.drop_witness.enter();
        let mut state = self.inner.lock();
        match &mut state.slots[self.index] {
            Slot::Live { leases, .. } | Slot::Unknown { leases } => *leases -= 1,
            Slot::Pending { leases } => {
                *leases -= 1;
                if *leases == 0 {
                    state.retired.push_back(self.index);
                }
            }
            _ => unreachable!("leased region cannot be free"),
        }
    }
}

impl BlockGroup {
    /// Marks a group's current durable publication. Old readers can keep the
    /// same blocks alive after the publication is replaced.
    pub fn set_published(&self, published: bool) {
        let mut state = self.0.inner.lock();
        self.0.set_published(&mut state, published);
    }
}

impl GroupHold {
    fn set_published(&self, state: &mut State, published: bool) {
        if self.published.swap(published, Ordering::Relaxed) == published {
            return;
        }
        for block in self.blocks.members() {
            let Slot::Live { published_data, published_metadata, .. } =
                &mut state.slots[block.id.index as usize]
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
        self.set_published(&mut state, false);
        let recovering = state.recovering;
        for block in self.blocks.members() {
            let position = block.id.index as usize;
            let slot = &mut state.slots[position];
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

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreationStage {
    Claim,
    FileSync,
    StateAllocation,
}
#[cfg(test)]
#[derive(Default)]
pub(crate) struct CreationFault {
    pub directory_sync: Option<file_io::DirectorySyncError>,
    pub stage: Option<CreationStage>,
    pub close: Option<i32>,
    pub remove: Option<i32>,
    pub sync: Option<i32>,
    pub closes: usize,
}
#[cfg(test)]
thread_local! { pub(crate) static CREATION_FAULT: std::cell::RefCell<CreationFault> = std::cell::RefCell::default(); }
#[cfg(test)]
fn creation_fault(stage: CreationStage) -> Result<(), BlockError> {
    CREATION_FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.stage != Some(stage) {
            return Ok(());
        }
        slot.stage = None;
        Err(match stage {
            CreationStage::StateAllocation => {
                BlockError::Memory(Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err())
            }
            _ => BlockError::Io(io::Error::from_raw_os_error(28)),
        })
    })
}
