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

//! File-backed metadata for the innermost storage instance. The manifest selects
//! a durable prefix of a records file. Snapshots pin its index and descriptor.
use super::{Backend, Cursor, Error, Range, Read, Result, Snapshot, Transaction, Write};
use file_io::{DirectoryDurability, DirectorySyncSummary, ExclusiveFile};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Read as IoRead, Seek, SeekFrom, Write as IoWrite},
    ops::Bound,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

const MAGIC: &[u8; 8] = b"METAIDX1";
const HEADER_BYTES: u64 = 12;
const DELETED: u64 = u64::MAX;
const COMPACT_DEAD_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy)]
struct Location {
    offset: u64,
    size: u64,
    // In-process serial number, independent of compaction moving the value.
    revision: u64,
}

#[derive(Clone, Copy, Default)]
struct Head {
    epoch: u64,
    end: u64,
    checksum: u64,
}

impl Head {
    fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("metadata-records-{}", self.epoch))
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 40 || &bytes[..8] != MAGIC {
            return Err(Error::Corrupt("invalid metadata manifest"));
        }
        let number = |offset| u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
        if checksum::crc32c(0, &bytes[..32]) != number(32) {
            return Err(Error::Corrupt("metadata manifest checksum"));
        }
        Ok(Self {
            epoch: number(8),
            end: number(16),
            checksum: number(24),
        })
    }

    fn publish(
        &self,
        dir: &Path,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<()> {
        let mut bytes = MAGIC.to_vec();
        for number in [self.epoch, self.end, self.checksum] {
            bytes.extend_from_slice(&number.to_be_bytes());
        }
        bytes.extend_from_slice(&checksum::crc32c(0, &bytes).to_be_bytes());
        let tmp = dir.join("metadata.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file_io::order_file_writes(&file)?;
        file_io::replace_file(&tmp, &dir.join("manifest"))?;
        durability
            .sync_directory(dir, summary)
            .map_err(|err| Error::Backend(Box::new(err)))?;
        file_io::order_device_writes(&file)?;
        Ok(())
    }
}

type Index = BTreeMap<Vec<u8>, Location>;

#[derive(Clone)]
struct View {
    file: Arc<File>,
    index: Arc<Index>,
}

impl View {
    fn load(&self, location: Location) -> Result<Vec<u8>> {
        let size =
            usize::try_from(location.size).map_err(|_| Error::Corrupt("invalid metadata size"))?;
        let mut value = vec![0; size];
        file_io::read_exact_at(&self.file, &mut value, location.offset)?;
        Ok(value)
    }
}

fn empty(range: &Range) -> bool {
    match (&range.start, &range.end) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a >= b
        }
    }
}

impl Read for View {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.index
            .get(key)
            .map(|&entry| self.load(entry))
            .transpose()
    }

    fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        if empty(&range) {
            return Ok(Cursor::new(std::iter::empty()));
        }
        Ok(Cursor::new(self.index.range((range.start, range.end)).map(
            |(key, &entry)| self.load(entry).map(|v| (key.clone(), v)),
        )))
    }
}

struct State {
    head: Head,
    view: View,
    live_bytes: u64,
    revision: u64,
    fenced: bool,
}

pub(super) struct FileStore {
    dir: PathBuf,
    durability: DirectoryDurability,
    state: Mutex<State>,
    _lock: ExclusiveFile,
}

impl FileStore {
    pub(super) fn open(
        dir: &Path,
        create: bool,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Self> {
        if create {
            fs::create_dir_all(dir)?;
        }
        let dir = dir.canonicalize()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(dir.join("metadata.lock"))?;
        let lock = ExclusiveFile::try_new(lock).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                Error::Busy
            } else {
                Error::Io(e)
            }
        })?;
        let (head, file) = match fs::read(dir.join("manifest")) {
            Ok(bytes) => {
                let head = Head::decode(&bytes)?;
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(head.path(&dir))?;
                (head, file)
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                // An interrupted bootstrap can leave its empty records file.
                let head = Head::default();
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("metadata-records-")
                        && (entry.path() != head.path(&dir) || entry.metadata()?.len() != 0)
                    {
                        return Err(Error::Corrupt("missing metadata manifest"));
                    }
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(head.path(&dir))?;
                file_io::order_file_writes(&file)?;
                durability
                    .sync_directory(&dir, summary)
                    .map_err(|e| Error::Backend(Box::new(e)))?;
                head.publish(&dir, durability, summary)?;
                (head, file)
            }
            Err(e) => return Err(e.into()),
        };
        if file.metadata()?.len() < head.end {
            return Err(Error::Corrupt("truncated metadata records"));
        }
        let (index, live_bytes) = recover(&file, head)?;
        // Complete directory ordering before reusing records after a process failure.
        durability
            .sync_directory(&dir, summary)
            .map_err(|e| Error::Backend(Box::new(e)))?;
        file_io::order_device_writes(&file)?;
        file.set_len(head.end)?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("metadata-records-"))
                .is_some_and(|s| s.parse::<u64>().is_ok())
                && entry.path() != head.path(&dir)
            {
                fs::remove_file(entry.path())?;
            }
        }
        let state = State {
            head,
            live_bytes,
            revision: 1,
            view: View {
                file: Arc::new(file),
                index: Arc::new(index),
            },
            fenced: false,
        };
        Ok(Self {
            dir,
            durability,
            state: Mutex::new(state),
            _lock: lock,
        })
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        let state = self.state.lock().map_err(|_| Error::Poisoned)?;
        if state.fenced {
            return Err(Error::Poisoned);
        }
        Ok(state)
    }
}

// Check the durable prefix without retaining the values in memory.
fn recover(file: &File, head: Head) -> Result<(Index, u64)> {
    let mut input = BufReader::new(file.take(head.end));
    let mut pos = 0;
    let mut sum = 0;
    let mut index = Index::new();
    while pos < head.end {
        let mut header = [0; HEADER_BYTES as usize];
        input.read_exact(&mut header)?;
        sum = checksum::crc32c(sum, &header);
        let key_size = u32::from_be_bytes(header[..4].try_into().unwrap()) as u64;
        let size = u64::from_be_bytes(header[4..].try_into().unwrap());
        let offset = pos
            .checked_add(HEADER_BYTES + key_size)
            .filter(|v| *v <= head.end)
            .ok_or(Error::Corrupt("invalid metadata key length"))?;
        let mut key = vec![0; key_size as usize];
        input.read_exact(&mut key)?;
        sum = checksum::crc32c(sum, &key);
        pos = offset;
        if size == DELETED {
            index.remove(&key);
            continue;
        }
        let end = offset
            .checked_add(size)
            .filter(|v| *v <= head.end)
            .ok_or(Error::Corrupt("invalid metadata value length"))?;
        while pos < end {
            let bytes = input.fill_buf()?;
            if bytes.is_empty() {
                return Err(Error::Corrupt("truncated metadata value"));
            }
            let len = (bytes.len() as u64).min(end - pos) as usize;
            sum = checksum::crc32c(sum, &bytes[..len]);
            input.consume(len);
            pos += len as u64;
        }
        index.insert(
            key,
            Location {
                offset,
                size,
                revision: 1,
            },
        );
    }
    if sum != head.checksum {
        return Err(Error::Corrupt("metadata records checksum"));
    }
    let live_bytes = index
        .iter()
        .map(|(k, v)| HEADER_BYTES + k.len() as u64 + v.size)
        .sum();
    Ok((index, live_bytes))
}

impl Backend for FileStore {
    fn snapshot(&self) -> Result<Snapshot> {
        Ok(Snapshot::new(self.state()?.view.clone()))
    }
    fn check_health(&self) -> Result<()> {
        self.state().map(drop)
    }
    fn begin(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new(Batch {
            store: self,
            base: self.state()?.view.clone(),
            changes: BTreeMap::new(),
            points: RefCell::default(),
            ranges: RefCell::default(),
        }))
    }
}

type Changes = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
struct Batch<'a> {
    store: &'a FileStore,
    base: View,
    changes: Changes,
    points: RefCell<BTreeSet<Vec<u8>>>,
    ranges: RefCell<Vec<Range>>,
}
impl Read for Batch<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.points.borrow_mut().insert(key.to_vec());
        match self.changes.get(key) {
            Some(v) => Ok(v.clone()),
            None => self.base.get(key),
        }
    }
    fn scan(&self, range: Range) -> Result<Cursor<'_>> {
        if empty(&range) {
            return Ok(Cursor::new(std::iter::empty()));
        }
        self.ranges.borrow_mut().push(range.clone());
        let mut keys: BTreeSet<&Vec<u8>> = self
            .base
            .index
            .range((range.start.clone(), range.end.clone()))
            .map(|(k, _)| k)
            .collect();
        keys.extend(self.changes.range((range.start, range.end)).map(|(k, _)| k));
        Ok(Cursor::new(keys.into_iter().filter_map(|k| {
            self.get(k).transpose().map(|r| r.map(|v| (k.clone(), v)))
        })))
    }
}

impl Write for Batch<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.changes.insert(key.to_vec(), Some(value.to_vec()));
        Ok(())
    }
    fn delete(&mut self, key: &[u8]) -> Result<bool> {
        let exists = self.get(key)?.is_some();
        if exists {
            self.changes.insert(key.to_vec(), None);
        }
        Ok(exists)
    }
    fn commit(self: Box<Self>) -> Result<()> {
        if self.changes.is_empty() {
            return Ok(());
        }
        let Self {
            store,
            base,
            changes,
            points,
            ranges,
        } = *self;
        let mut state = store.state()?;
        if !Arc::ptr_eq(&state.view.index, &base.index) {
            for k in points.borrow().iter().chain(changes.keys()) {
                if state.view.index.get(k).map(|v| v.revision)
                    != base.index.get(k).map(|v| v.revision)
                {
                    return Err(Error::Conflict);
                }
            }
            for range in ranges.into_inner() {
                let bounds = (range.start, range.end);
                let new = state
                    .view
                    .index
                    .range(bounds.clone())
                    .map(|(k, v)| (k, v.revision));
                let old = base.index.range(bounds).map(|(k, v)| (k, v.revision));
                if new.ne(old) {
                    return Err(Error::Conflict);
                }
            }
        }
        drop(base);
        if let Err(err) = state.apply(store, changes) {
            state.fenced = true;
            return Err(err);
        }
        Ok(())
    }
}

struct Appender<'a> {
    out: BufWriter<&'a File>,
    head: Head,
}
impl Appender<'_> {
    fn append(
        &mut self,
        key: &[u8],
        value: Option<&[u8]>,
        revision: u64,
    ) -> Result<Option<Location>> {
        let key_size =
            u32::try_from(key.len()).map_err(|_| Error::Corrupt("metadata key length overflow"))?;
        let mut header = [0; HEADER_BYTES as usize];
        header[..4].copy_from_slice(&key_size.to_be_bytes());
        header[4..].copy_from_slice(&value.map_or(DELETED, |v| v.len() as u64).to_be_bytes());
        let offset = self.head.end + HEADER_BYTES + key_size as u64;
        for part in [&header[..], key, value.unwrap_or_default()] {
            self.head.checksum = checksum::crc32c(self.head.checksum, part);
            self.out.write_all(part)?;
            self.head.end += part.len() as u64;
        }
        Ok(value.map(|v| Location {
            offset,
            size: v.len() as u64,
            revision,
        }))
    }
    fn finish(mut self) -> Result<Head> {
        self.out.flush()?;
        file_io::order_file_writes(self.out.get_ref())?;
        Ok(self.head)
    }
}

impl State {
    fn apply(&mut self, store: &FileStore, changes: Changes) -> Result<()> {
        self.revision += 1;
        let mut handle = &*self.view.file;
        handle.seek(SeekFrom::Start(self.head.end))?;
        let mut append = Appender {
            out: BufWriter::new(handle),
            head: self.head,
        };
        let index = Arc::make_mut(&mut self.view.index);
        for (key, value) in changes {
            let key_bytes = HEADER_BYTES + key.len() as u64;
            if let Some(old) = index.remove(&key) {
                self.live_bytes -= key_bytes + old.size;
            }
            if let Some(new) = append.append(&key, value.as_deref(), self.revision)? {
                self.live_bytes += key_bytes + new.size;
                index.insert(key, new);
            }
        }
        let next = append.finish()?;
        let dead = next.end - self.live_bytes;
        if dead >= COMPACT_DEAD_BYTES && dead >= self.live_bytes {
            // Select the packed file in the same atomic manifest update as the batch.
            let epoch = next
                .epoch
                .checked_add(1)
                .ok_or(Error::Corrupt("metadata epoch overflow"))?;
            let head = Head {
                epoch,
                ..Head::default()
            };
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(head.path(&store.dir))?;
            let mut writer = Appender {
                out: BufWriter::new(&file),
                head,
            };
            for (key, loc) in index.iter_mut() {
                let mut bytes = vec![0; loc.size as usize];
                file_io::read_exact_at(handle, &mut bytes, loc.offset)?;
                *loc = writer.append(key, Some(&bytes), loc.revision)?.unwrap();
            }
            self.head = writer.finish()?;
            store
                .durability
                .sync_directory(&store.dir, &mut Default::default())
                .map_err(|e| Error::Backend(Box::new(e)))?;
            self.head
                .publish(&store.dir, store.durability, &mut Default::default())?;
            self.view.file = Arc::new(file);
            // Old readers still own the previous file descriptor.
            fs::remove_file(next.path(&store.dir))?;
        } else {
            next.publish(&store.dir, store.durability, &mut Default::default())?;
            self.head = next;
        }
        Ok(())
    }
}
