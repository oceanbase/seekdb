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

use crate::BatchError;
use arrow_buffer::Buffer;
use bytes::Bytes;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

const ALIGNMENT: usize = 64;
pub const DEFAULT_IDLE_BYTES: usize = 256 * 1024;

/// The execution owner supplies an account. Dropping its reservation releases
/// the charge, even after the worker and its cache have gone away.
pub trait MemoryAccount: Send + Sync {
    /// Optional weak link so non-column users of the same budget can
    /// release idle blocks before returning a memory limit error.
    fn register_cache(&self, _cache: IdleCache) {}

    /// An upper bound, used only to decide whether another doubling
    /// could ever coexist with the working allocation.
    fn capacity_limit(&self) -> usize {
        usize::MAX
    }

    /// Estimated capacity after reclaiming idle blocks and, if requested,
    /// excess capacity of unpublished columns between writes.
    /// All loans still have to own a reservation.
    fn available_bytes(&self, _include_prefixes: bool) -> usize {
        usize::MAX
    }

    fn reserve_bytes(&self, bytes: usize) -> Result<Box<dyn CapacityReservation>, BatchError>;
}

pub trait CapacityReservation: Send + Sync {
    fn resize(&mut self, bytes: usize) -> Result<(), BatchError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub requests: u64,
    pub hits: u64,
    pub allocations: u64,
    /// Successful allocator resizes, including a previous working size
    /// restored on an empty block. A resize can move the allocation.
    pub resizes: u64,
    pub active_bytes: usize,
    pub idle_bytes: usize,
    pub peak_active_bytes: usize,
    pub peak_idle_bytes: usize,
    pub peak_bytes: usize,
}

#[derive(Clone)]
pub struct VectorCache(Arc<Cache>);

#[derive(Clone)]
pub struct IdleCache(Weak<Cache>);

impl IdleCache {
    pub fn idle_bytes(&self) -> usize {
        self.0
            .upgrade()
            .map_or(0, |cache| cache.lock().stats.idle_bytes)
    }

    /// Estimate how much a reservation could recover before asking the
    /// account to trim other writers. Never block on a writer or count
    /// a checked-out prefix.
    pub fn prefix_slack(&self) -> usize {
        let Some(cache) = self.0.upgrade() else {
            return 0;
        };
        let count = cache.lock().prefixes.len();
        let mut bytes: usize = 0;
        for index in 0..count {
            let prefix = cache.lock().prefixes.get(index).and_then(Weak::upgrade);
            let Some(prefix) = prefix else { continue };
            let Ok(slot) = prefix.try_lock() else {
                continue;
            };
            if let Some(writer) = slot.as_ref() {
                bytes = bytes.saturating_add(writer.slack());
            }
        }
        bytes
    }

    pub fn is_alive(&self) -> bool {
        self.0.strong_count() != 0
    }

    pub fn reclaim(&self) {
        if let Some(cache) = self.0.upgrade() {
            cache.drain(false);
        }
    }

    /// Only trim unpublished prefixes if the account still needs space
    /// after evicting idle blocks. Stop at the first successful reservation.
    pub fn trim_until(&self, retry: impl FnMut() -> Result<(), usize>) -> bool {
        self.0
            .upgrade()
            .is_some_and(|cache| cache.trim_until(retry))
    }
}

struct Cache {
    account: Option<Arc<dyn MemoryAccount>>,
    state: Mutex<State>,
}

struct State {
    blocks: Vec<Block>,
    prefixes: Vec<Weak<Mutex<Option<BufferWriter>>>>,
    stats: CacheStats,
    idle_limit: usize,
    closed: bool,
}

struct Block {
    data: Vec<u8>,
    start: usize,
    working_bytes: usize,
    _charge: Option<Box<dyn CapacityReservation>>,
}

/// Vec::shrink_to aborts on allocation failure, even when keeping the
/// old allocation would be fine. A failed realloc leaves the Vec intact.
fn try_shrink(data: &mut Vec<u8>, target: usize) -> bool {
    if target == 0 || target < data.len() || target >= data.capacity() {
        return false;
    }
    let layout = std::alloc::Layout::array::<u8>(data.capacity()).expect("valid Vec capacity");
    let (ptr, len, capacity) = std::mem::take(data).into_raw_parts();
    // SAFETY: the unique Vec<u8> used the global allocator with this
    // nonzero layout. No slice has escaped. Both sizes cover len bytes.
    // Reconstruct exactly one Vec from the surviving allocation with
    // the corresponding capacity, without any intervening fallible work.
    unsafe {
        let next = std::alloc::realloc(ptr, layout, target);
        if next.is_null() {
            *data = Vec::from_raw_parts(ptr, len, capacity);
            false
        } else {
            *data = Vec::from_raw_parts(next, len, target);
            true
        }
    }
}

impl Block {
    fn capacity(&self) -> usize {
        self.data.capacity() - self.start
    }

    /// No initialized prefix or published reader survives a return to
    /// idle. Restore the working capacity under the account before the
    /// next writer starts, without copying any of its live values.
    fn restore(mut self) -> Result<Self, BatchError> {
        let bytes = self.working_bytes;
        let charge = self._charge.as_mut().ok_or(BatchError::MemoryLimit)?;
        charge.resize(bytes)?;
        self.data.clear();
        self.data
            .try_reserve_exact(bytes)
            .map_err(|_| BatchError::MemoryLimit)?;
        if self.data.capacity() != bytes {
            charge.resize(self.data.capacity())?;
        }
        self.start = self.data.as_ptr().align_offset(ALIGNMENT);
        self.data.resize(self.start, 0);
        self.working_bytes = 0;
        Ok(self)
    }

    fn new(capacity: usize, account: Option<&dyn MemoryAccount>) -> Result<Self, BatchError> {
        let bytes = capacity
            .checked_add(ALIGNMENT - 1)
            .filter(|&size| size <= isize::MAX as usize)
            .ok_or(BatchError::CapacityOverflow)?;
        let mut charge = account
            .map(|account| account.reserve_bytes(bytes))
            .transpose()?;
        let mut data = Vec::<u8>::new();
        data.try_reserve_exact(bytes)
            .map_err(|_| BatchError::MemoryLimit)?;
        if data.capacity() > bytes {
            if let Some(charge) = &mut charge {
                charge.resize(data.capacity())?;
            }
        }
        let start = data.as_ptr().align_offset(ALIGNMENT);
        data.resize(start, 0);
        Ok(Self {
            data,
            start,
            _charge: charge,
            working_bytes: 0,
        })
    }
}

impl Cache {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn drain(&self, close: bool) {
        let mut state = self.lock();
        state.closed |= close;
        state.stats.idle_bytes = 0;
        let blocks = std::mem::take(&mut state.blocks);
        drop(state);
        drop(blocks);
    }

    fn trim_until(&self, mut retry: impl FnMut() -> Result<(), usize>) -> bool {
        // No cache lock while trimming. A reservation resize can call
        // back into this account, and a writer may be resuming elsewhere.
        let count = self.lock().prefixes.len();
        for index in 0..count {
            let prefix = self.lock().prefixes.get(index).and_then(Weak::upgrade);
            let Some(prefix) = prefix else { continue };
            let Err(shortfall) = retry() else { return true };
            {
                let Ok(mut slot) = prefix.try_lock() else {
                    continue;
                };
                let Some(writer) = slot.as_mut() else {
                    continue;
                };
                let _ = writer.shrink(Some(shortfall));
            }
        }
        retry().is_ok()
    }

    fn take(self: &Arc<Self>, capacity: usize) -> Result<BufferWriter, BatchError> {
        self.acquire(capacity, false)?
            .ok_or(BatchError::MemoryLimit)
    }

    fn acquire(
        self: &Arc<Self>,
        capacity: usize,
        idle_only: bool,
    ) -> Result<Option<BufferWriter>, BatchError> {
        let mut state = self.lock();
        if state.closed {
            return Err(BatchError::Closed);
        }
        state.stats.requests += 1;
        let index = state
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| {
                // Keep the reservation and growth decisions identical on
                // a hit and a miss, regardless of the alignment padding.
                block.capacity() >= capacity
                    && (self.account.is_none()
                        || block.data.capacity() == capacity.saturating_add(ALIGNMENT - 1))
            })
            .min_by_key(|(_, block)| block.data.capacity())
            .map(|(index, _)| index);
        let restore = if index.is_none() && !idle_only {
            capacity.checked_add(ALIGNMENT - 1).and_then(|bytes| {
                state
                    .blocks
                    .iter()
                    .position(|block| block.working_bytes == bytes)
            })
        } else {
            None
        };
        let mut idle = index.or(restore).map(|index| {
            let block = state.blocks.swap_remove(index);
            state.stats.idle_bytes -= block.data.capacity();
            block
        });
        let block = if let Some(block) = idle.take_if(|_| restore.is_none()) {
            state.stats.hits += 1;
            block
        } else if idle_only {
            return Ok(None);
        } else {
            // Both restoration and allocation can re-enter the cache to
            // reclaim idle memory. A failed restore drops its reservation.
            drop(state);
            let restored = idle.and_then(|block| block.restore().ok());
            let resized = restored.is_some();
            let block = if let Some(block) = restored {
                block
            } else {
                let allocate = || Block::new(capacity, self.account.as_deref());
                match allocate() {
                    Err(BatchError::MemoryLimit) => {
                        self.drain(false);
                        allocate()?
                    }
                    result => result?,
                }
            };
            state = self.lock();
            if state.closed {
                drop(state);
                return Err(BatchError::Closed);
            }
            if resized {
                state.stats.resizes += 1;
                state.stats.hits += 1;
            } else {
                state.stats.allocations += 1;
            }
            block
        };
        let stats = &mut state.stats;
        stats.active_bytes += block.data.capacity();
        stats.peak_active_bytes = stats.peak_active_bytes.max(stats.active_bytes);
        stats.peak_bytes = stats.peak_bytes.max(stats.active_bytes + stats.idle_bytes);
        Ok(Some(BufferWriter {
            owner: Arc::downgrade(self),
            block: Some(block),
        }))
    }

    fn put(&self, mut block: Block) {
        // Reservation destructors belong to the account. Run them only
        // after unlocking, including when evicting several smaller blocks.
        let mut evicted = Vec::new();
        let mut state = self.lock();
        let bytes = block.data.capacity();
        state.stats.active_bytes -= bytes;
        if state.closed || bytes > state.idle_limit {
            return;
        }
        let shortage = bytes.saturating_sub(state.idle_limit - state.stats.idle_bytes);
        if shortage > 0 {
            let smaller = state
                .blocks
                .iter()
                .map(|old| old.data.capacity())
                .filter(|&size| size < bytes)
                .sum::<usize>();
            if smaller < shortage || evicted.try_reserve(state.blocks.len()).is_err() {
                return;
            }
            while bytes > state.idle_limit - state.stats.idle_bytes {
                let Some(index) = state
                    .blocks
                    .iter()
                    .position(|old| old.data.capacity() < bytes)
                else {
                    return;
                };
                let old = state.blocks.swap_remove(index);
                state.stats.idle_bytes -= old.data.capacity();
                evicted.push(old);
            }
        }
        if state.blocks.try_reserve(1).is_ok() {
            block.data.truncate(block.start);
            state.stats.idle_bytes += bytes;
            state.stats.peak_idle_bytes = state.stats.peak_idle_bytes.max(state.stats.idle_bytes);
            state.blocks.push(block);
        }
    }
}

impl VectorCache {
    pub fn new(idle_limit: usize) -> Self {
        Self::create(idle_limit, None)
    }

    pub fn with_account(idle_limit: usize, account: Arc<dyn MemoryAccount>) -> Self {
        let cache = Self::create(idle_limit, Some(account.clone()));
        account.register_cache(IdleCache(Arc::downgrade(&cache.0)));
        cache
    }

    fn create(idle_limit: usize, account: Option<Arc<dyn MemoryAccount>>) -> Self {
        Self(Arc::new(Cache {
            account,
            state: Mutex::new(State {
                blocks: Vec::new(),
                prefixes: Vec::new(),
                stats: CacheStats::default(),
                idle_limit,
                closed: false,
            }),
        }))
    }

    pub fn stats(&self) -> CacheStats {
        self.0.lock().stats
    }

    pub fn idle_bytes(&self) -> usize {
        self.stats().idle_bytes
    }

    pub fn clear_idle(&self) {
        self.0.drain(false);
    }

    pub fn close(&self) {
        self.0.drain(true);
    }

    // Keep the reservation with the immutable payload even after its
    // producing operator and its local cache have been dropped.
    pub(super) fn share(&self, bytes: Arc<[u8]>, retained: usize) -> Result<Buffer, BatchError> {
        struct Shared {
            data: Arc<[u8]>,
            _charge: Option<Box<dyn CapacityReservation>>,
        }
        impl AsRef<[u8]> for Shared {
            fn as_ref(&self) -> &[u8] {
                &self.data
            }
        }
        let charge = self
            .0
            .account
            .as_ref()
            .map(|a| a.reserve_bytes(retained))
            .transpose()?;
        Ok(Buffer::from(Bytes::from_owner(Shared {
            data: bytes,
            _charge: charge,
        })))
    }

    pub fn borrow(&self, capacity: usize) -> Result<BufferWriter, BatchError> {
        if capacity == 0 {
            if self.0.lock().closed {
                return Err(BatchError::Closed);
            }
            return Ok(BufferWriter {
                owner: Arc::downgrade(&self.0),
                block: None,
            });
        }
        self.0.take(capacity)
    }
}

/// A partially written variable column can return unused capacity
/// between appends. The cache only holds a weak reference. While the
/// producer has the buffer (including during a guest call), the slot is
/// empty and the cache cannot access it. Published Arrow arrays never
/// enter this registry.
#[derive(Default)]
pub(super) struct Prefix {
    slot: Option<Arc<Mutex<Option<BufferWriter>>>>,
    len: usize,
}

impl Prefix {
    pub(super) fn suspend(&mut self, writer: &mut BufferWriter) {
        let Some(block) = &writer.block else { return };
        let used = writer.len();
        if block._charge.is_none() || block.data.capacity() <= used + ALIGNMENT - 1 {
            return;
        }
        if self.slot.is_none() {
            let Some(cache) = writer.owner.upgrade() else {
                return;
            };
            let mut state = cache.lock();
            state.prefixes.retain(|prefix| prefix.strong_count() != 0);
            if state.prefixes.try_reserve(1).is_err() {
                return;
            }
            let slot = Arc::new(Mutex::new(None));
            state.prefixes.push(Arc::downgrade(&slot));
            self.slot = Some(slot);
        }
        self.len = used;
        *self
            .slot
            .as_ref()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(writer.take());
    }

    pub(super) fn resume(&mut self, writer: &mut BufferWriter) {
        if self.len != 0 {
            let mut slot = self
                .slot
                .as_ref()
                .unwrap()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *writer = slot.take().expect("suspended prefix");
            self.len = 0;
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }
}

/// Owns one aligned range. Growth accounts for both allocations until the
/// initialized prefix has been copied. A sealed buffer only retains a Weak.
pub struct BufferWriter {
    owner: Weak<Cache>,
    block: Option<Block>,
}

impl BufferWriter {
    pub(crate) fn take(&mut self) -> Self {
        Self {
            owner: self.owner.clone(),
            block: self.block.take(),
        }
    }

    fn slack(&self) -> usize {
        self.block.as_ref().map_or(0, |block| {
            block
                .data
                .capacity()
                .saturating_sub(self.len() + ALIGNMENT - 1)
        })
    }

    fn ensure(&mut self, len: usize, remaining: usize) -> Result<&mut Block, BatchError> {
        if self
            .block
            .as_ref()
            .is_none_or(|block| len > block.capacity())
        {
            let owner = self.owner.upgrade().ok_or(BatchError::Closed)?;
            // With a live old block the account may have room for a useful
            // growth increment but not for a full doubling. Halve the spare
            // space before falling back to the exact requested size.
            if self.is_empty() {
                if let Some(block) = self.block.take() {
                    owner.put(block);
                }
            }
            let mut spare = if remaining != 0 {
                self.len().saturating_mul(2).saturating_sub(len)
            } else {
                0
            };
            // A working block over half the account cannot coexist with
            // its next replacement. Give that request a chance to recover
            // unpublished tails. Otherwise prefer an affordable increment
            // before displacing a sibling's working capacity.
            if spare > 0 {
                if let Some(account) = owner.account.as_ref() {
                    let desired = (len + spare).saturating_add(ALIGNMENT - 1);
                    let own = self.slack();
                    let mut capacity = account.available_bytes(false).saturating_add(own);
                    // Keep the sibling working sets if a smaller growth
                    // step fits. When even the exact replacement needs
                    // their slack, choose the step before trimming them.
                    if desired > capacity {
                        let minimum = len.saturating_add(ALIGNMENT - 1);
                        if minimum > capacity || desired > account.capacity_limit() / 2 {
                            let reclaimable = account.available_bytes(true).saturating_add(own);
                            // An oversized request that misses by a
                            // little can still save a later replacement.
                            // Require at least half its growth increment
                            // before cutting into a sibling for that bet.
                            if minimum > capacity
                                || minimum.saturating_add(spare / 2) <= reclaimable
                            {
                                capacity = reclaimable;
                            }
                        }
                    }
                    // A smaller retry may no longer qualify for trimming
                    // our own prefix. Price each increment using exactly
                    // the slack its retry can actually release.
                    while spare > 0 {
                        let can_trim = remaining == 1 || len + spare > account.capacity_limit() / 2;
                        let available = if can_trim {
                            capacity
                        } else {
                            capacity.saturating_sub(own)
                        };
                        if (len + spare).saturating_add(ALIGNMENT - 1) <= available {
                            break;
                        }
                        spare = if spare < ALIGNMENT { 0 } else { spare / 2 };
                    }
                }
            }
            let mut tried_prefix = false;
            let mut next = loop {
                match owner.take(len + spare) {
                    Err(BatchError::MemoryLimit)
                        if !tried_prefix
                            && (spare == 0
                                || remaining == 1
                                || owner.account.as_ref().is_some_and(|account| {
                                    len + spare > account.capacity_limit() / 2
                                }))
                            && self.block.as_ref().is_some_and(|block| {
                                block.data.capacity() > self.len() + ALIGNMENT - 1
                            }) =>
                    {
                        // Prefer the full increment if a subsequent growth
                        // would need two blocks larger than half the limit,
                        // or if only one field remains. Otherwise back off
                        // before trimming an already small working block.
                        tried_prefix = true;
                        self.shrink(Some(usize::MAX))?;
                    }
                    Err(BatchError::MemoryLimit | BatchError::CapacityOverflow) if spare > 0 => {
                        spare = if spare < ALIGNMENT { 0 } else { spare / 2 };
                    }
                    Err(BatchError::MemoryLimit)
                        if self.block.as_ref().is_some_and(|block| {
                            block.data.capacity() > self.len() + ALIGNMENT - 1
                        }) =>
                    {
                        // Spare space in the old allocation can prevent
                        // even the exact replacement from fitting. Copy
                        // just the initialized prefix to a smaller block
                        // before trying the exact request one last time.
                        let mut prefix = owner.take(self.len())?;
                        self.transfer_to(&mut prefix);
                        break owner.take(len)?;
                    }
                    result => break result?,
                }
            };
            self.transfer_to(&mut next);
        }
        Ok(self.block.as_mut().expect("a nonempty allocation"))
    }

    /// Return unused speculative storage as soon as the final size is
    /// known. Shrinking the private Vec keeps a single reservation and
    /// does not put the former, oversized block on the idle list.
    pub(crate) fn trim_spare(&mut self) -> Result<(), BatchError> {
        self.shrink(None)
    }

    fn shrink(&mut self, shortfall: Option<usize>) -> Result<(), BatchError> {
        let used = self.len();
        let Some(block) = self.block.as_mut() else {
            return Ok(());
        };
        let Some(charge) = &mut block._charge else {
            return Ok(());
        };
        let old = block.data.capacity();
        // Returning more than the deficit can force another growth
        // while the replacement and the prefix still have to coexist.
        let target = (used + ALIGNMENT - 1).max(old.saturating_sub(shortfall.unwrap_or(old)));
        if old <= target {
            return Ok(());
        }
        // After warm-up keep both the working and finished sizes in
        // circulation. An optional trim must never evict idle blocks.
        if let Some(owner) = self.owner.upgrade().filter(|_| shortfall.is_none()) {
            if let Ok(Some(mut smaller)) = owner.acquire(used, true) {
                self.transfer_to(&mut smaller);
                return Ok(());
            }
        }
        if !try_shrink(&mut block.data, target) {
            return Ok(());
        }
        block.working_bytes = block.working_bytes.max(old);
        let actual = block.data.capacity();
        // A shrinking allocator can move the base. Realign within the
        // retained prefix before publishing any pointer to Arrow.
        let start = block.data.as_ptr().align_offset(ALIGNMENT);
        if start != block.start {
            let initialized = block.data.len();
            block.data.resize(initialized.max(start + used), 0);
            block.data.copy_within(block.start..initialized, start);
            block.data.truncate(start + used);
            block.start = start;
        }
        if let Some(owner) = self.owner.upgrade() {
            let mut state = owner.lock();
            state.stats.active_bytes -= old - actual;
            state.stats.resizes += 1;
        }
        charge.resize(actual)
    }

    fn transfer_to(&mut self, next: &mut Self) {
        let block = next.block.as_mut().expect("a nonempty allocation");
        block.data.extend_from_slice(self.as_ref());
        std::mem::swap(self, next);
    }

    pub fn extend(&mut self, bytes: &[u8]) -> Result<(), BatchError> {
        self.append_bytes(bytes, usize::MAX)
    }

    pub(crate) fn append_bytes(
        &mut self,
        bytes: &[u8],
        remaining: usize,
    ) -> Result<(), BatchError> {
        if !bytes.is_empty() {
            let len = self
                .len()
                .checked_add(bytes.len())
                .ok_or(BatchError::CapacityOverflow)?;
            self.ensure(len, remaining)?.data.extend_from_slice(bytes);
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.as_ref().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn resize(&mut self, len: usize) -> Result<(), BatchError> {
        if len != 0 || self.block.is_some() {
            let block = self.ensure(len, usize::MAX)?;
            block.data.resize(block.start + len, 0);
        }
        Ok(())
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        self.block
            .as_mut()
            .map_or(&mut [], |block| &mut block.data[block.start..])
    }

    pub fn seal(self) -> Buffer {
        if self.block.is_none() {
            return Buffer::from(Vec::<u64>::new());
        }
        Buffer::from(Bytes::from_owner(self))
    }
}

impl AsRef<[u8]> for BufferWriter {
    fn as_ref(&self) -> &[u8] {
        self.block
            .as_ref()
            .map_or(&[], |block| &block.data[block.start..])
    }
}

impl Drop for BufferWriter {
    fn drop(&mut self) {
        if let (Some(cache), Some(block)) = (self.owner.upgrade(), self.block.take()) {
            cache.put(block);
        }
    }
}
