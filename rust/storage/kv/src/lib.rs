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

//! Local, ordered byte-key storage. One writer holds a transaction through
//! read/modify/write; readers pin immutable roots and do not hold its lock.
//!
//! Commits write only modified tree paths and overflow pages, sync them, then
//! publish one of two checksummed root pages and sync again. Concurrent commits
//! share root publication; callers wait for the final sync or write barrier.
//! On macOS, acknowledged commits may still be in the device cache. No WAL, SLOG,
//! database dependency, full key index, or background thread is required.
//! The module owns `data`, `lock`, and a rebuildable `allocation.tmp` in its
//! directory. Opening scans the two recovery trees to rebuild allocation
//! state with bounded memory. Freed pages are reused; the file is not compacted
//! or shrunk. An I/O error during a write requires reopening the store: a
//! failed commit may already have reached disk.
//!
//! Keys are compared lexicographically as bytes. Callers encode their own
//! namespaces and records; transactions may atomically change multiple keys.
//! Limits bound transaction bookkeeping and snapshot retention. Returned
//! values belong to callers and can be up to [`MAX_VALUE_SIZE`] bytes.

mod file;
mod page;

use std::cmp::Ordering as KeyOrder;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use file::{read_exact_at, write_all_at, Allocation, FileLock, LIVE};
use page::{decode_overflow, encode_overflow, encode_root, Child, Entry, Key, Node, Root, Value};
use page::{INLINE_KEY_SIZE, INLINE_VALUE_SIZE, KEY_PREFIX_SIZE, MAX_DEPTH, PAYLOAD_SIZE};
pub use page::{MAX_KEY_SIZE, MAX_VALUE_SIZE, PAGE_SIZE};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync {
        path: std::path::PathBuf,
        source: file_io::DirectorySyncError,
    },
    Corrupt(&'static str),
    Busy,
    KeyTooLarge,
    ValueTooLarge,
    TransactionTooLarge,
    TransactionAborted,
    Poisoned,
    InvalidOptions,
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(output, "KV I/O error: {error}"),
            Self::DirectorySync { path, source } => {
                write!(output, "KV directory sync {}: {source}", path.display())
            }
            Self::Corrupt(message) => write!(output, "corrupt KV storage: {message}"),
            Self::Busy => output.write_str("KV storage is already open"),
            Self::KeyTooLarge => output.write_str("KV key exceeds the size limit"),
            Self::ValueTooLarge => output.write_str("KV value exceeds the size limit"),
            Self::TransactionTooLarge => output.write_str("KV transaction exceeds the page limit"),
            Self::TransactionAborted => output.write_str("KV transaction has a failed mutation"),
            Self::Poisoned => output.write_str("KV storage must be reopened after a write failure"),
            Self::InvalidOptions => output.write_str("KV limits must be nonzero"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::DirectorySync { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Maximum total allocated and retired pages tracked by one transaction.
    pub max_transaction_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_transaction_pages: 4096,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Range {
    pub start: Bound<Vec<u8>>,
    pub end: Bound<Vec<u8>>,
}

impl Default for Range {
    fn default() -> Self {
        Self::all()
    }
}

impl Range {
    pub fn all() -> Self {
        Self {
            start: Bound::Unbounded,
            end: Bound::Unbounded,
        }
    }

    pub fn prefix(prefix: &[u8]) -> Self {
        let mut upper = prefix.to_vec();
        let end = loop {
            match upper.pop() {
                Some(255) => (),
                Some(byte) => {
                    upper.push(byte + 1);
                    break Bound::Excluded(upper);
                }
                None => break Bound::Unbounded,
            }
        };
        Self {
            start: Bound::Included(prefix.to_vec()),
            end,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub generation: u64,
    /// Data-file page writes by this transaction. A shared root write is
    /// counted only for the caller that performs the group publication.
    pub pages_written: u64,
    pub bytes_written: u64,
}

#[derive(Clone)]
pub struct Store {
    shared: Arc<Shared>,
}

struct Shared {
    data: File,
    writer: Mutex<Writer>,
    committed: Condvar,
    visible: Mutex<Visible>,
    poisoned: AtomicBool,
    options: Options,
    // Keep last: allocation scratch cleanup must finish before unlocking.
    _lock: FileLock,
}

// Bound unacknowledged work while a caller performs I/O without the writer lock.
const MAX_PENDING_COMMITS: u64 = 64;

struct Writer {
    // Includes staged transactions. Only `roots` and `visible` are durable.
    head: Root,
    flushing: bool,
    roots: [Option<Root>; 2],
    slot: usize,
    allocation: Allocation,
    writes: u64,
    oldest_seen: u64,
}

// A panicking publisher must wake all waiters and reject dependent writes.
struct Flush<'a> {
    shared: &'a Shared,
    finished: bool,
}

impl Drop for Flush<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // Pair the notification with the mutex used by condition waiters.
            let _writer = self.shared.writer.lock();
            self.shared.poison();
        }
    }
}

struct Visible {
    root: Root,
    pins: BTreeMap<u64, usize>,
}

impl Store {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(
            directory,
            Options::default(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
        )
    }

    /// Recover a published store without initializing missing metadata.
    pub fn open_existing(directory: impl AsRef<Path>) -> Result<Self> {
        Self::open_directory(
            directory.as_ref(),
            Options::default(),
            file_io::DirectoryDurability::Required,
            &mut file_io::DirectorySyncSummary::default(),
            false,
        )
    }

    pub fn open_with_options(
        directory: impl AsRef<Path>,
        options: Options,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        Self::open_directory(directory.as_ref(), options, durability, summary, true)
    }

    fn open_directory(
        directory: &Path,
        options: Options,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
        allow_create: bool,
    ) -> Result<Self> {
        summary.clear();
        if options.max_transaction_pages == 0 {
            return Err(Error::InvalidOptions);
        }
        let files = file::open(directory, durability, summary, allow_create)?;
        let root = files.roots[files.slot].unwrap();
        let store = Self {
            shared: Arc::new(Shared {
                data: files.data,
                writer: Mutex::new(Writer {
                    head: root,
                    flushing: false,
                    roots: files.roots,
                    slot: files.slot,
                    allocation: files.allocation,
                    writes: 0,
                    oldest_seen: 0,
                }),
                committed: Condvar::new(),
                visible: Mutex::new(Visible {
                    root,
                    pins: BTreeMap::new(),
                }),
                poisoned: AtomicBool::new(false),
                options,
                _lock: files.lock,
            }),
        };
        let writer = store.shared.writer.lock().map_err(|_| Error::Poisoned)?;
        rebuild(&store.shared, &writer.allocation, root, root.page, 0, LIVE)?;
        if let Some(previous) = writer.roots[1 - writer.slot] {
            // Pages unique to the fallback root become reusable when that
            // root is superseded. They must not remain LIVE forever.
            rebuild(
                &store.shared,
                &writer.allocation,
                previous,
                previous.page,
                0,
                root.generation,
            )?;
        }
        // Validate both recovery trees before modifying the authoritative
        // file. Only an uncommitted append can leave a partial tail.
        let complete_length = writer.allocation.pages * PAGE_SIZE as u64;
        if store.shared.data.metadata()?.len() != complete_length {
            store.shared.data.set_len(complete_length)?;
        }
        drop(writer);
        Ok(store)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.shared.check()?;
        let mut visible = self.shared.visible.lock().map_err(|_| Error::Poisoned)?;
        let root = visible.root;
        Ok(self.pin_root(&mut visible, root))
    }

    /// Pin the selected root and its durable fallback under one publication barrier.
    /// Owners of externally stored data must account for both recovery roots.
    pub fn recovery_snapshots(&self) -> Result<(Snapshot, Option<Snapshot>)> {
        let mut writer = self.shared.writer.lock().map_err(|_| Error::Poisoned)?;
        while writer.flushing {
            self.shared.check()?;
            writer = self.shared.committed.wait(writer).map_err(|_| Error::Poisoned)?;
        }
        self.shared.check()?;
        let mut visible = self.shared.visible.lock().map_err(|_| Error::Poisoned)?;
        let root = visible.root;
        let current = self.pin_root(&mut visible, root);
        let fallback = writer.roots[1 - writer.slot].map(|root| self.pin_root(&mut visible, root));
        Ok((current, fallback))
    }

    fn pin_root(&self, visible: &mut Visible, root: Root) -> Snapshot {
        *visible.pins.entry(root.generation).or_default() += 1;
        Snapshot {
            shared: Arc::clone(&self.shared),
            root,
        }
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.snapshot()?.get(key)
    }

    /// Serializes read/modify/write. Commit releases the writer while waiting
    /// for publication; later writers may build on its staged root. Do not reenter
    /// this method from a transaction. Existing snapshots remain readable.
    pub fn begin(&self) -> Result<Transaction<'_>> {
        let mut writer = self.shared.writer.lock().map_err(|_| Error::Poisoned)?;
        loop {
            self.shared.check()?;
            if writer.head.generation - writer.roots[writer.slot].unwrap().generation
                < MAX_PENDING_COMMITS
            {
                break;
            }
            writer = self
                .shared
                .committed
                .wait(writer)
                .map_err(|_| Error::Poisoned)?;
        }
        let visible = self.shared.visible.lock().map_err(|_| Error::Poisoned)?;
        let mut oldest = writer
            .roots
            .iter()
            .flatten()
            .map(|root| root.generation)
            .min()
            .unwrap();
        if let Some((&generation, _)) = visible.pins.first_key_value() {
            oldest = oldest.min(generation);
        }
        drop(visible);
        if oldest != writer.oldest_seen {
            writer.allocation.revisit();
            writer.oldest_seen = oldest;
        }
        let root = writer.head;
        let initial_writes = writer.writes;
        Ok(Transaction {
            shared: &self.shared,
            writer,
            root: root.page,
            generation: root.generation,
            oldest,
            allocated: BTreeSet::new(),
            retired: BTreeSet::new(),
            draft_nodes: None,
            initial_writes,
            dirty: false,
            failed: false,
            completed: false,
        })
    }
}

impl Shared {
    fn check(&self) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            Err(Error::Poisoned)
        } else {
            Ok(())
        }
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
        self.committed.notify_all();
    }

    fn wait_published(&self, generation: u64) -> Result<u64> {
        let mut writer = self.writer.lock().map_err(|_| Error::Poisoned)?;
        loop {
            self.check()?;
            if writer.roots[writer.slot].unwrap().generation >= generation {
                return Ok(0);
            }
            if writer.flushing {
                writer = self.committed.wait(writer).map_err(|_| Error::Poisoned)?;
                continue;
            }
            let root = writer.head;
            let slot = 1 - writer.slot;
            writer.flushing = true;
            let mut flush = Flush {
                shared: self,
                finished: false,
            };
            drop(writer);
            // New transactions build on head while this immutable root syncs.
            // Their retire generations are newer than both published roots, so
            // they cannot reuse pages referenced by this publication.
            let result = self.publish(root, slot);
            flush.finished = true;
            writer = self.writer.lock().map_err(|_| Error::Poisoned)?;
            writer.flushing = false;
            if let Err(error) = result {
                self.poison();
                return Err(error);
            }
            self.check()?;
            writer.roots[slot] = Some(root);
            writer.slot = slot;
            match self.visible.lock() {
                Ok(mut visible) => visible.root = root,
                Err(_) => {
                    self.poison();
                    return Err(Error::Poisoned);
                }
            }
            self.committed.notify_all();
            return Ok(1);
        }
    }

    fn publish(&self, root: Root, slot: usize) -> Result<()> {
        #[cfg(test)]
        tests::at("before-data-sync")?;
        file_io::order_file_writes(&self.data)?;
        #[cfg(test)]
        tests::at("after-data-sync")?;
        let buffer = encode_root(root);
        #[cfg(test)]
        if tests::is_crash_stage("during-root-write") {
            write_all_at(&self.data, &buffer[..24], slot as u64 * PAGE_SIZE as u64)?;
            self.data.sync_all()?;
            tests::at("during-root-write")?;
        }
        write_all_at(&self.data, &buffer, slot as u64 * PAGE_SIZE as u64)?;
        #[cfg(test)]
        tests::at("after-root-write")?;
        // The installed root must precede later reuse of retired pages.
        file_io::order_file_writes(&self.data)?;
        #[cfg(test)]
        tests::at("after-root-sync")?;
        Ok(())
    }

    fn read_page(&self, id: u64, pages: u64) -> Result<[u8; PAGE_SIZE]> {
        if id < 2 || id >= pages || id > u64::MAX / PAGE_SIZE as u64 {
            return Err(Error::Corrupt("page address outside committed storage"));
        }
        let mut page = [0; PAGE_SIZE];
        read_exact_at(&self.data, &mut page, id * PAGE_SIZE as u64)?;
        Ok(page)
    }

    fn node(&self, id: u64, pages: u64) -> Result<Node> {
        Node::decode(&self.read_page(id, pages)?, id)
    }

    fn compare_key(&self, key: &Key, target: &[u8], pages: u64) -> Result<KeyOrder> {
        if let Some(order) = key.compare_prefix(target, target.len()) {
            return Ok(order);
        }
        let mut order = KeyOrder::Equal;
        let mut offset = key.prefix.len();
        self.walk_chain(key.head, key.length - offset, pages, |_, bytes| {
            if order == KeyOrder::Equal {
                let end = offset + bytes.len();
                order = bytes.cmp(&target[offset.min(target.len())..end.min(target.len())]);
                offset = end;
            }
            Ok(order == KeyOrder::Equal)
        })?;
        if order == KeyOrder::Equal {
            order = key.length.cmp(&target.len());
        }
        Ok(order)
    }

    fn key_bytes(&self, key: &Key, pages: u64) -> Result<Vec<u8>> {
        self.expand_key(key.prefix.clone(), key.head, key.length, pages)
    }

    fn expand_key(&self, mut prefix: Vec<u8>, head: u64, length: usize, pages: u64) -> Result<Vec<u8>> {
        if head != 0 {
            let remaining = length - prefix.len();
            prefix.reserve_exact(remaining);
            self.walk_chain(head, remaining, pages, |_, bytes| {
                prefix.extend_from_slice(bytes);
                Ok(true)
            })?;
        }
        Ok(prefix)
    }

    fn value(&self, value: &Value, pages: u64) -> Result<Vec<u8>> {
        if value.head == 0 {
            return Ok(value.inline.clone());
        }
        let mut result = Vec::with_capacity(value.length);
        self.walk_chain(value.head, value.length, pages, |_, bytes| {
            result.extend_from_slice(bytes);
            Ok(true)
        })?;
        Ok(result)
    }

    fn walk_chain(
        &self,
        mut id: u64,
        mut remaining: usize,
        pages: u64,
        mut visit: impl FnMut(u64, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        while id != 0 {
            let page = self.read_page(id, pages)?;
            let (next, bytes) = decode_overflow(&page, id)?;
            if bytes.len() > remaining || bytes.len() != remaining.min(PAYLOAD_SIZE - 8) {
                return Err(Error::Corrupt("invalid overflow chain length"));
            }
            if !visit(id, bytes)? {
                return Ok(());
            }
            remaining -= bytes.len();
            id = next;
        }
        if remaining != 0 {
            return Err(Error::Corrupt("truncated overflow chain"));
        }
        Ok(())
    }
}

pub struct Snapshot {
    shared: Arc<Shared>,
    root: Root,
}

pub struct RangeEstimate {
    pub bytes: u64,
    pub split_keys: Vec<Vec<u8>>,
}

impl Snapshot {
    pub fn pin_same_root(&self) -> Result<Self> {
        let mut visible = self.shared.visible.lock().map_err(|_| Error::Poisoned)?;
        *visible.pins.get_mut(&self.root.generation).unwrap() += 1;
        Ok(Self {
            shared: Arc::clone(&self.shared),
            root: self.root,
        })
    }

    pub fn generation(&self) -> u64 {
        self.root.generation
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.shared.check()?;
        get(&self.shared, self.root.page, self.root.pages, key)
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        self.shared.check()?;
        Cursor::new(&self.shared, self.root.page, self.root.pages, range)
    }

    pub fn scan_reverse(&self, range: Range) -> Result<Cursor<'_>> {
        self.shared.check()?;
        Cursor::new_ordered(&self.shared, self.root.page, self.root.pages, range, true)
    }

    /// Visit the first matching key of each leaf that intersects the range.
    /// Values, including overflow values, are never read.
    pub fn leaf_starts_where<'a>(
        &'a self,
        range: Range,
        mut matches: impl FnMut(&[u8]) -> bool + 'a,
    ) -> Result<impl Iterator<Item = Result<Vec<u8>>> + 'a> {
        self.shared.check()?;
        let mut cursor = CursorState::new_ordered(
            &self.shared, self.root.page, self.root.pages, range, false,
        )?;
        let mut first = true;
        Ok(std::iter::from_fn(move || {
            if cursor.done {
                return None;
            }
            let result = (|| {
                self.shared.check()?;
                loop {
                    if !first && !cursor.advance(&self.shared)? {
                        return Ok(None);
                    }
                    let entries = cursor.leaf.as_slice();
                    let start = if first {
                        self.range_index(
                            entries,
                            &cursor.range.start,
                            matches!(cursor.range.start, Bound::Excluded(_)),
                            0,
                            |entry| &entry.key,
                        )?
                    } else {
                        0
                    };
                    first = false;
                    for entry in &entries[start..] {
                        let key = self.expanded_key(&entry.key)?;
                        let beyond = match &cursor.range.end {
                            Bound::Included(end) => key > *end,
                            Bound::Excluded(end) => key >= *end,
                            Bound::Unbounded => false,
                        };
                        if beyond {
                            return Ok(None);
                        }
                        if matches(&key) {
                            return Ok(Some(key));
                        }
                    }
                }
            })().transpose();
            cursor.done = !matches!(result, Some(Ok(_)));
            result
        }))
    }

    /// Sample the tree at the first level where the requested range spans
    /// multiple children. Estimate each child from one representative path.
    pub fn estimate_range(&self, range: &Range, parts: usize) -> Result<RangeEstimate> {
        self.shared.check()?;
        let mut page = self.root.page;
        let mut estimate = RangeEstimate { bytes: 0, split_keys: Vec::new() };
        for depth in 0..MAX_DEPTH {
            match self.shared.node(page, self.root.pages)? {
                Node::Leaf(entries) => {
                    let start = self.range_index(&entries, &range.start,
                        matches!(range.start, Bound::Excluded(_)), 0, |entry| &entry.key)?;
                    let end = self.range_index(&entries, &range.end,
                        matches!(range.end, Bound::Included(_)), entries.len(), |entry| &entry.key)?;
                    let entries = &entries[start.min(end)..end];
                    estimate.bytes = leaf_bytes(entries);
                    for index in split_indices(entries.len(), parts) {
                        estimate.split_keys.push(self.expanded_key(&entries[index].key)?);
                    }
                    return Ok(estimate);
                }
                Node::Branch(children) => {
                    let start = match &range.start {
                        Bound::Unbounded => 0,
                        Bound::Included(key) | Bound::Excluded(key) => {
                            check_key(key)?;
                            child_index(&self.shared, &children, key, self.root.pages)?
                        }
                    };
                    let end = self.range_index(&children, &range.end,
                        matches!(range.end, Bound::Included(_)), children.len(), |child| &child.key)?;
                    let children = &children[start.min(end)..end];
                    if children.len() <= 1 {
                        let Some(child) = children.first() else { return Ok(estimate); };
                        page = child.page;
                        continue;
                    }
                    let child_bytes = self.estimate_subtree(children[children.len() / 2].page, depth + 1)?;
                    estimate.bytes = child_bytes.saturating_mul(children.len() as u64);
                    for index in split_indices(children.len(), parts) {
                        estimate.split_keys.push(self.expanded_key(&children[index].key)?);
                    }
                    return Ok(estimate);
                }
            }
        }
        Err(Error::Corrupt("tree depth limit exceeded"))
    }

    fn range_index<T>(
        &self,
        items: &[T],
        bound: &Bound<Vec<u8>>,
        include_equal: bool,
        unbounded: usize,
        key: impl Fn(&T) -> &Key,
    ) -> Result<usize> {
        let bytes = match bound {
            Bound::Included(bytes) | Bound::Excluded(bytes) => bytes,
            Bound::Unbounded => return Ok(unbounded),
        };
        check_key(bytes)?;
        Ok(match key_position(&self.shared, items, bytes, self.root.pages, key)? {
            Ok(index) => index + usize::from(include_equal),
            Err(index) => index,
        })
    }

    fn expanded_key(&self, key: &Key) -> Result<Vec<u8>> {
        self.shared.expand_key(key.prefix.clone(), key.head, key.length, self.root.pages)
    }

    fn estimate_subtree(&self, mut page: u64, depth: usize) -> Result<u64> {
        let mut branches = 1_u64;
        for _ in depth..MAX_DEPTH {
            match self.shared.node(page, self.root.pages)? {
                Node::Leaf(entries) => return Ok(branches.saturating_mul(leaf_bytes(&entries))),
                Node::Branch(children) => {
                    branches = branches.saturating_mul(children.len() as u64);
                    page = children[children.len() / 2].page;
                }
            }
        }
        Err(Error::Corrupt("tree depth limit exceeded"))
    }
}

fn leaf_bytes(entries: &[Entry]) -> u64 {
    entries.iter().map(|entry| (entry.key.length + entry.value.length) as u64).sum()
}

fn split_indices(count: usize, parts: usize) -> impl Iterator<Item = usize> {
    let parts = parts.min(count);
    (1..parts).map(move |part| part * count / parts)
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        match self.shared.visible.lock() {
            Ok(mut visible) => {
                let count = visible.pins.get_mut(&self.root.generation).unwrap();
                *count -= 1;
                if *count == 0 {
                    visible.pins.remove(&self.root.generation);
                }
            }
            Err(error) => {
                // Release visible before acquiring writer, preserving lock order.
                drop(error);
                let _writer = self.shared.writer.lock();
                self.shared.poison();
            }
        }
    }
}

pub struct Transaction<'a> {
    shared: &'a Arc<Shared>,
    writer: MutexGuard<'a, Writer>,
    root: u64,
    generation: u64,
    oldest: u64,
    allocated: BTreeSet<u64>,
    retired: BTreeSet<u64>,
    draft_nodes: Option<BTreeMap<u64, Node>>,
    initial_writes: u64,
    dirty: bool,
    failed: bool,
    completed: bool,
}

struct WrittenNode {
    first: Vec<u8>,
    page: u64,
}

impl Transaction<'_> {
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.check()?;
        get(self.shared, self.root, self.writer.allocation.pages, key)
    }

    pub fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        self.check()?;
        Cursor::new(self.shared, self.root, self.writer.allocation.pages, range)
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.check()?;
        let result = self.put_inner(key, value);
        self.finish_mutation(result)
    }

    /// Apply puts in iterator order and write each changed tree page once.
    /// The ordinary transaction page limit also bounds the private draft nodes.
    pub fn put_batch<'row>(
        &mut self,
        rows: impl IntoIterator<Item = (&'row [u8], &'row [u8])>,
    ) -> Result<()> {
        self.check()?;
        // An iterator can unwind after changing the private root. Keep the
        // transaction uncommittable until all of its draft pages are on disk.
        self.failed = true;
        self.draft_nodes = Some(BTreeMap::new());
        let result = rows.into_iter().try_for_each(|(key, value)| self.put_inner(key, value));
        let draft = self.draft_nodes.take().unwrap();
        let result = result.and_then(|()| {
            for (id, node) in draft {
                self.write_page(id, &node.encode(id)?)?;
            }
            Ok(())
        });
        self.failed = false;
        self.finish_mutation(result)
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<bool> {
        self.check()?;
        let result = self.delete_inner(key);
        self.finish_mutation(result)
    }

    fn check(&self) -> Result<()> {
        self.shared.check()?;
        if self.failed {
            Err(Error::TransactionAborted)
        } else {
            Ok(())
        }
    }

    fn finish_mutation<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.failed = true;
            if matches!(error, Error::Io(_) | Error::Corrupt(_)) {
                self.shared.poison();
            }
        }
        result
    }

    fn put_inner(&mut self, key: &[u8], bytes: &[u8]) -> Result<()> {
        check_key(key)?;
        if bytes.len() > MAX_VALUE_SIZE {
            return Err(Error::ValueTooLarge);
        }
        let value = self.make_value(bytes)?;
        let children = self.modify(self.root, key, Some(value), 0)?;
        self.set_root(children)?;
        self.dirty = true;
        Ok(())
    }

    fn delete_inner(&mut self, key: &[u8]) -> Result<bool> {
        check_key(key)?;
        if find(self.shared, self.root, self.writer.allocation.pages, key)?.is_none() {
            return Ok(false);
        }
        let children = self.modify(self.root, key, None, 0)?;
        self.set_root(children)?;
        self.collapse_root()?;
        self.dirty = true;
        Ok(true)
    }

    fn set_root(&mut self, mut children: Vec<WrittenNode>) -> Result<()> {
        self.root = match children.len() {
            0 => self.write_node(None, Node::Leaf(Vec::new()))?,
            1 => children.pop().unwrap().page,
            _ => {
                let children = children
                    .into_iter()
                    .map(|node| self.make_child(node))
                    .collect::<Result<Vec<_>>>()?;
                self.write_node(None, Node::Branch(children))?
            }
        };
        Ok(())
    }

    // Lazy deletion can leave a unary root. Insertion preserves or grows
    // the number of children and needs no extra root page read.
    fn collapse_root(&mut self) -> Result<()> {
        while let Node::Branch(children) =
            self.shared.node(self.root, self.writer.allocation.pages)?
        {
            if children.len() != 1 {
                break;
            }
            let old = self.root;
            self.root = children[0].page;
            self.retire_key(&children[0].key)?;
            self.retire(old)?;
        }
        Ok(())
    }

    fn modify(
        &mut self,
        id: u64,
        key: &[u8],
        value: Option<Value>,
        depth: usize,
    ) -> Result<Vec<WrittenNode>> {
        if depth >= MAX_DEPTH {
            return Err(Error::Corrupt("tree depth limit exceeded"));
        }
        let pages = self.writer.allocation.pages;
        let mut node = match self.draft_nodes.as_mut().and_then(|nodes| nodes.remove(&id)) {
            Some(node) => node,
            None => self.shared.node(id, pages)?,
        };
        match &mut node {
            Node::Leaf(entries) => {
                let position = key_position(self.shared, entries, key, pages, |entry| &entry.key)?;
                match (position, value) {
                    (Ok(index), Some(value)) => {
                        self.retire_value(&entries[index].value)?;
                        entries[index].value = value;
                    }
                    (Ok(index), None) => {
                        let entry = entries.remove(index);
                        self.retire_value(&entry.value)?;
                        self.retire_key(&entry.key)?;
                    }
                    (Err(index), Some(value)) => entries.insert(
                        index,
                        Entry {
                            key: self.make_key(key)?,
                            value,
                        },
                    ),
                    (Err(_), None) => return Err(Error::Corrupt("missing delete target")),
                }
            }
            Node::Branch(children) => {
                let index = child_index(self.shared, children, key, pages)?;
                let written = self.modify(children[index].page, key, value, depth + 1)?;
                let mut old = Some(children.remove(index).key);
                let mut replacement = Vec::with_capacity(written.len());
                for child in written {
                    if let Some(prior) = old.as_ref() {
                        if self.shared.compare_key(prior, &child.first, pages)? == KeyOrder::Equal {
                            replacement.push(Child { key: old.take().unwrap(), page: child.page });
                            continue;
                        }
                    }
                    replacement.push(self.make_child(child)?);
                }
                if let Some(old) = old {
                    self.retire_key(&old)?;
                }
                children.splice(index..index, replacement);
            }
        }
        if node.len() == 0 {
            self.retire(id)?;
            return Ok(Vec::new());
        }
        let right = if node.encoded_size() > PAYLOAD_SIZE {
            Some(node.split()?)
        } else {
            None
        };
        let first = self.shared.key_bytes(node.first_key().unwrap(), self.writer.allocation.pages)?;
        let mut children = vec![WrittenNode { first, page: self.write_node(Some(id), node)? }];
        if let Some(right) = right {
            let first = self.shared.key_bytes(right.first_key().unwrap(), self.writer.allocation.pages)?;
            children.push(WrittenNode { first, page: self.write_node(None, right)? });
        }
        Ok(children)
    }

    fn reserve_tracking(&self) -> Result<()> {
        if self.allocated.len() + self.retired.len() >= self.shared.options.max_transaction_pages {
            Err(Error::TransactionTooLarge)
        } else {
            Ok(())
        }
    }

    fn allocate(&mut self) -> Result<u64> {
        self.reserve_tracking()?;
        let page = self.writer.allocation.allocate(self.oldest)?;
        self.allocated.insert(page);
        Ok(page)
    }

    fn retire(&mut self, page: u64) -> Result<()> {
        if self.allocated.remove(&page) {
            self.writer.allocation.retire(page, 0)?;
        } else if !self.retired.contains(&page) {
            self.reserve_tracking()?;
            self.retired.insert(page);
        }
        Ok(())
    }

    fn write_page(&mut self, id: u64, bytes: &[u8; PAGE_SIZE]) -> Result<()> {
        write_all_at(&self.shared.data, bytes, id * PAGE_SIZE as u64)?;
        self.writer.writes += 1;
        Ok(())
    }

    fn write_node(&mut self, previous: Option<u64>, node: Node) -> Result<u64> {
        let id = match previous {
            Some(id) if self.allocated.contains(&id) => id,
            previous => {
                if let Some(id) = previous {
                    self.retire(id)?;
                }
                self.allocate()?
            }
        };
        if let Some(nodes) = &mut self.draft_nodes {
            nodes.insert(id, node);
        } else {
            self.write_page(id, &node.encode(id)?)?;
        }
        Ok(id)
    }

    fn make_child(&mut self, node: WrittenNode) -> Result<Child> {
        Ok(Child { key: self.make_key(&node.first)?, page: node.page })
    }

    fn make_key(&mut self, bytes: &[u8]) -> Result<Key> {
        let (prefix, head) = if bytes.len() <= INLINE_KEY_SIZE {
            (bytes, 0)
        } else {
            let (prefix, tail) = bytes.split_at(KEY_PREFIX_SIZE);
            (prefix, self.write_chain(tail)?)
        };
        Ok(Key { prefix: prefix.to_vec(), length: bytes.len(), head })
    }

    fn make_value(&mut self, bytes: &[u8]) -> Result<Value> {
        if bytes.len() <= INLINE_VALUE_SIZE {
            return Ok(Value {
                length: bytes.len(),
                head: 0,
                inline: bytes.to_vec(),
            });
        }
        Ok(Value {
            length: bytes.len(),
            head: self.write_chain(bytes)?,
            inline: Vec::new(),
        })
    }

    fn write_chain(&mut self, bytes: &[u8]) -> Result<u64> {
        let mut head = 0;
        for chunk in bytes.chunks(PAYLOAD_SIZE - 8).rev() {
            let id = self.allocate()?;
            self.write_page(id, &encode_overflow(id, head, chunk)?)?;
            head = id;
        }
        Ok(head)
    }

    fn retire_value(&mut self, value: &Value) -> Result<()> {
        self.retire_chain(value.head, value.length)
    }

    fn retire_key(&mut self, key: &Key) -> Result<()> {
        self.retire_chain(key.head, key.length - key.prefix.len())
    }

    fn retire_chain(&mut self, head: u64, length: usize) -> Result<()> {
        if head == 0 {
            return Ok(());
        }
        let shared = Arc::clone(self.shared);
        shared.walk_chain(head, length, self.writer.allocation.pages, |id, _| {
            self.retire(id).map(|()| true)
        })
    }

    /// Returns after the transaction's root is synced or ordered for writeback.
    /// On publication failure, the store requires reopening. A failed group
    /// must not release potentially published pages.
    pub fn commit(mut self) -> Result<CommitInfo> {
        self.check()?;
        let generation = if self.dirty {
            self.generation
                .checked_add(1)
                .filter(|generation| *generation < LIVE)
                .ok_or(Error::Corrupt("generation exhausted"))?
        } else {
            self.generation
        };
        if self.dirty {
            // Retiring before publication is safe: allocation remains pinned by
            // both published roots (and readers), which precede this generation.
            self.completed = true;
            for &page in &self.retired {
                if let Err(error) = self.writer.allocation.retire(page, generation) {
                    self.shared.poison();
                    return Err(error);
                }
            }
            self.writer.head = Root {
                generation,
                page: self.root,
                pages: self.writer.allocation.pages,
            };
        }
        self.completed = true;
        let mut info = self.info(generation);
        let shared = self.shared;
        drop(self);
        // Read-only transactions can depend on a staged predecessor too.
        let root_writes = shared.wait_published(generation)?;
        info.pages_written += root_writes;
        info.bytes_written += root_writes * PAGE_SIZE as u64;
        Ok(info)
    }

    fn info(&self, generation: u64) -> CommitInfo {
        let pages_written = self.writer.writes - self.initial_writes;
        CommitInfo {
            generation,
            pages_written,
            bytes_written: pages_written * PAGE_SIZE as u64,
        }
    }

    pub fn rollback(self) {
        // Drop performs the bounded cleanup of unpublished pages.
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.shared.poison();
        }
        if !self.completed {
            for &page in &self.allocated {
                if self.writer.allocation.retire(page, 0).is_err() {
                    self.shared.poison();
                    break;
                }
            }
        }
    }
}

fn check_key(key: &[u8]) -> Result<()> {
    if key.len() > MAX_KEY_SIZE {
        Err(Error::KeyTooLarge)
    } else {
        Ok(())
    }
}

fn key_position<T>(
    shared: &Shared,
    items: &[T],
    key: &[u8],
    pages: u64,
    stored: impl Fn(&T) -> &Key,
) -> Result<std::result::Result<usize, usize>> {
    let (mut begin, mut end) = (0, items.len());
    while begin < end {
        let middle = begin + (end - begin) / 2;
        match shared.compare_key(stored(&items[middle]), key, pages)? {
            KeyOrder::Less => begin = middle + 1,
            KeyOrder::Equal => return Ok(Ok(middle)),
            KeyOrder::Greater => end = middle,
        }
    }
    Ok(Err(begin))
}

fn child_index(shared: &Shared, children: &[Child], key: &[u8], pages: u64) -> Result<usize> {
    Ok(key_position(shared, children, key, pages, |child| &child.key)?
        .unwrap_or_else(|index| index.saturating_sub(1)))
}

fn find(shared: &Shared, mut id: u64, pages: u64, key: &[u8]) -> Result<Option<Value>> {
    check_key(key)?;
    for _ in 0..MAX_DEPTH {
        match shared.node(id, pages)? {
            Node::Leaf(mut entries) => {
                return Ok(key_position(shared, &entries, key, pages, |entry| &entry.key)?
                    .ok()
                    .map(|index| entries.remove(index).value));
            }
            Node::Branch(children) => id = children[child_index(shared, &children, key, pages)?].page,
        }
    }
    Err(Error::Corrupt("tree depth limit exceeded"))
}

fn get(shared: &Shared, id: u64, pages: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
    find(shared, id, pages, key)?
        .map(|value| shared.value(&value, pages))
        .transpose()
}

pub type Record = (Vec<u8>, Vec<u8>);

/// Streams the tree in order. Holds one page per tree level and one result
/// value, rather than collecting all matching keys. Its borrow keeps the
/// source snapshot alive, or prevents mutation of its source transaction.
pub struct Cursor<'a> {
    shared: &'a Shared,
    state: CursorState,
}

struct CursorState {
    pages: u64,
    range: Range,
    stack: Vec<(Vec<Child>, usize)>,
    leaf: std::vec::IntoIter<Entry>,
    reverse: bool,
    done: bool,
}

impl<'a> Cursor<'a> {
    fn new(shared: &'a Shared, root: u64, pages: u64, range: Range) -> Result<Self> {
        Self::new_ordered(shared, root, pages, range, false)
    }

    fn new_ordered(shared: &'a Shared, root: u64, pages: u64, range: Range, reverse: bool) -> Result<Self> {
        Ok(Self {
            shared,
            state: CursorState::new_ordered(shared, root, pages, range, reverse)?,
        })
    }

    /// Advance to a matching key without loading skipped values.
    pub fn next_where(&mut self, matches: impl FnMut(&[u8]) -> bool) -> Option<Result<Record>> {
        self.state.next_matching(self.shared, matches)
    }

    /// Advance without reading the value's overflow pages.
    pub fn next_key(&mut self) -> Option<Result<Vec<u8>>> {
        self.state.next_entry(self.shared).map(|entry| entry.map(|entry| entry.0))
    }

    /// Read the first value byte. An empty value is distinct from cursor end.
    pub fn next_value_byte(&mut self) -> Option<Result<Option<u8>>> {
        let (_, value) = match self.state.next_entry(self.shared)? {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error)),
        };
        if value.head == 0 {
            return Some(Ok(value.inline.first().copied()));
        }
        let mut byte = None;
        let result = self.shared.walk_chain(value.head, value.length, self.state.pages, |_, bytes| {
            byte = bytes.first().copied();
            Ok(false)
        });
        if result.is_err() {
            self.state.done = true;
        }
        Some(result.map(|()| byte))
    }
}

impl CursorState {
    fn new_ordered(shared: &Shared, root: u64, pages: u64, range: Range, reverse: bool) -> Result<Self> {
        for bound in [&range.start, &range.end] {
            if let Bound::Included(key) | Bound::Excluded(key) = bound {
                check_key(key)?;
            }
        }
        let bound = if reverse { &range.end } else { &range.start };
        let start = match bound {
            Bound::Included(key) | Bound::Excluded(key) => Some(key.clone()),
            Bound::Unbounded => None,
        };
        let mut cursor = Self {
            pages,
            range,
            stack: Vec::new(),
            leaf: Vec::new().into_iter(),
            reverse,
            done: false,
        };
        cursor.descend(shared, root, start.as_deref())?;
        Ok(cursor)
    }

    fn descend(&mut self, shared: &Shared, mut id: u64, key: Option<&[u8]>) -> Result<()> {
        loop {
            if self.stack.len() >= MAX_DEPTH {
                return Err(Error::Corrupt("tree depth limit exceeded"));
            }
            match shared.node(id, self.pages)? {
                Node::Leaf(entries) => {
                    self.leaf = entries.into_iter();
                    return Ok(());
                }
                Node::Branch(children) => {
                    let index = if let Some(key) = key {
                        child_index(shared, &children, key, self.pages)?
                    } else if self.reverse {
                        children.len() - 1
                    } else {
                        0
                    };
                    id = children[index].page;
                    self.stack.push((children, index));
                }
            }
        }
    }

    fn advance(&mut self, shared: &Shared) -> Result<bool> {
        while let Some((children, index)) = self.stack.last_mut() {
            let next = if self.reverse {
                index.checked_sub(1)
            } else {
                Some(*index + 1).filter(|&i| i < children.len())
            };
            if let Some(next) = next {
                *index = next;
                let page = children[next].page;
                self.descend(shared, page, None)?;
                return Ok(true);
            }
            self.stack.pop();
        }
        Ok(false)
    }

    fn read_entry(&mut self, shared: &Shared) -> Result<Option<(Vec<u8>, Value)>> {
        shared.check()?;
        loop {
            let next = if self.reverse { self.leaf.next_back() } else { self.leaf.next() };
            if let Some(entry) = next {
                let current = shared.expand_key(entry.key.prefix, entry.key.head, entry.key.length, self.pages)?;
                let before = match &self.range.start {
                    Bound::Included(key) => current < *key,
                    Bound::Excluded(key) => current <= *key,
                    Bound::Unbounded => false,
                };
                let after = match &self.range.end {
                    Bound::Included(key) => current > *key,
                    Bound::Excluded(key) => current >= *key,
                    Bound::Unbounded => false,
                };
                let (skip, done) = if self.reverse { (after, before) } else { (before, after) };
                if done {
                    return Ok(None);
                }
                if !skip {
                    return Ok(Some((current, entry.value)));
                }
            } else if !self.advance(shared)? {
                return Ok(None);
            }
        }
    }

    fn next_entry(&mut self, shared: &Shared) -> Option<Result<(Vec<u8>, Value)>> {
        if self.done {
            return None;
        }
        match self.read_entry(shared) {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }

    fn next_matching(
        &mut self,
        shared: &Shared,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> Option<Result<Record>> {
        loop {
            let entry = match self.next_entry(shared)? {
                Ok(entry) if matches(&entry.0) => entry,
                Ok(_) => continue,
                Err(error) => return Some(Err(error)),
            };
            return Some(match shared.value(&entry.1, self.pages) {
                Ok(value) => Ok((entry.0, value)),
                Err(error) => {
                    self.done = true;
                    Err(error)
                }
            });
        }
    }
}

impl Iterator for Cursor<'_> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_where(|_| true)
    }
}

// Recovery walks only committed trees. Allocation and retire state are
// reconstructed on disk, so neither crash cleanup nor open needs an O(N)
// in-memory bitmap, page-id set, or key index.
fn rebuild(
    shared: &Shared,
    allocation: &Allocation,
    root: Root,
    id: u64,
    depth: usize,
    state: u64,
) -> Result<Vec<u8>> {
    if depth >= MAX_DEPTH {
        return Err(Error::Corrupt("tree depth limit exceeded"));
    }
    let node = shared.node(id, root.pages)?;
    allocation.mark_reachable(id, state)?;
    let mut first = Vec::new();
    let mut previous: Option<Vec<u8>> = None;
    let mut check_key = |key: &Key| -> Result<Vec<u8>> {
        let bytes = if key.head != 0 {
            let mut bytes = key.prefix.clone();
            shared.walk_chain(key.head, key.length - bytes.len(), root.pages, |page, part| {
                allocation.mark_reachable(page, state)?;
                bytes.extend_from_slice(part);
                Ok(true)
            })?;
            bytes
        } else {
            key.prefix.clone()
        };
        if let Some(previous) = &previous {
            if previous >= &bytes {
                return Err(Error::Corrupt("unordered tree keys"));
            }
        } else {
            first.clone_from(&bytes);
        }
        previous = Some(bytes.clone());
        Ok(bytes)
    };
    match node {
        Node::Leaf(entries) => {
            for entry in entries {
                check_key(&entry.key)?;
                if entry.value.head != 0 {
                    shared.walk_chain(entry.value.head, entry.value.length, root.pages, |page, _| {
                        allocation.mark_reachable(page, state).map(|()| true)
                    })?;
                }
            }
        }
        Node::Branch(children) => {
            for child in children {
                let key = check_key(&child.key)?;
                let first = rebuild(shared, allocation, root, child.page, depth + 1, state)?;
                if first != key {
                    return Err(Error::Corrupt("branch separator differs from child"));
                }
            }
        }
    }
    Ok(first)
}

#[cfg(test)]
mod tests;
