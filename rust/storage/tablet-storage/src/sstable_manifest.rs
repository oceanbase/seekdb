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

//! Durable selection and lifetime of the SSTables referenced by tablet metadata.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use storage_io::{BlockConfig, BlockError, BlockFile, BlockObjectRef, SpaceBudget, UnmarkedBlockFile};
use transaction::TabletId;

use crate::{metadata::Key, sstable, PhysicalTablet, TabletView};

mod allocation;
use allocation::{Space, Delta, Install};

#[cfg(test)]
thread_local! {
    pub(crate) static INTERRUPT_AFTER_COMMIT: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

const REFERENCE_SIZE: usize = 24;

#[derive(Debug)]
pub enum Error {
    Metadata(storage_metadata::Error),
    Storage(sstable::Error),
    Corrupt,
    Stale,
    Fenced,
    CommitUnknown(Box<Error>),
}

impl From<storage_metadata::Error> for Error {
    fn from(error: storage_metadata::Error) -> Self {
        Self::Metadata(error)
    }
}

impl From<sstable::Error> for Error {
    fn from(error: sstable::Error) -> Self {
        Self::Storage(error)
    }
}

impl From<BlockError> for Error {
    fn from(error: BlockError) -> Self {
        Self::Storage(error.into())
    }
}

type Result<T> = std::result::Result<T, Error>;
type Views = BTreeMap<TabletId, Arc<TabletView>>;
type ViewChanges = Vec<(TabletId, Option<Arc<TabletView>>)>;

pub struct Store {
    metadata: storage_metadata::Store,
    data: BlockFile,
    publication: Arc<Mutex<Space>>,
    state: RwLock<State>,
}

fn needs_history(view: &TabletView) -> bool {
    match view.tables.as_slice() {
        [] => false,
        [one] => !one.single_version_at(view.published_through()),
        _ => true,
    }
}

struct State {
    // Derived under the publication lock, rebuilt during manifest recovery.
    candidates: BTreeSet<TabletId>,
    views: Views,
    // Keep both generations alive when the result of a metadata commit is unknown.
    uncertain: Option<ViewChanges>,
}

impl Store {
    pub fn open(
        metadata: storage_metadata::Store,
        path: &Path,
        config: BlockConfig,
        budget: SpaceBudget,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        let snapshot = metadata.snapshot()?;
        let mut references = BTreeMap::new();
        for entry in snapshot.scan(Key::Manifest.range())? {
            let (key, value) = entry?;
            let tablet = Key::Manifest.tablet(&key).ok_or(Error::Corrupt)?;
            if tablet.0 == 0 {
                return Err(Error::Corrupt);
            }
            references.insert(tablet, decode(Some(&value))?);
        }
        let mut file = if references.is_empty() && snapshot.get(allocation::HEADER)?.is_none() {
            UnmarkedBlockFile::open(path, config, budget, durability, summary)?
        } else {
            UnmarkedBlockFile::open_existing(path, config)?
        };
        let space = Space::open(&metadata, &snapshot, &mut file, !references.is_empty())?;
        let mut views = Views::new();
        // Each family is ordered by the big-endian tablet ID. Merge the
        // sparse families with roots without a point read per tablet.
        let mut floors = snapshot.scan(Key::HistoryFloor.range())?.peekable();
        let mut baselines = snapshot.scan(Key::MajorBaseline.range())?.peekable();
        let mut attempts = snapshot.scan(Key::BackfillAttempt.range())?.peekable();
        for entry in snapshot.scan(Key::Root.range())? {
            let (key, root) = entry?;
            let tablet = Key::Root.tablet(&key).ok_or(Error::Corrupt)?;
            let tables = references
                .remove(&tablet)
                .unwrap_or_default()
                .into_iter()
                .map(|reference| Ok(Arc::new(sstable::Sstable::recover(&mut file, tablet, reference)?)))
                .collect::<Result<Vec<_>>>()?;
            let mut root = Some(root);
            let view = load_view(tablet, tables, |family| {
                let cursor = match family {
                    Key::Root => return Ok(root.take()),
                    Key::HistoryFloor => &mut floors,
                    Key::MajorBaseline => &mut baselines,
                    Key::BackfillAttempt => &mut attempts,
                    _ => return snapshot.get(&family.for_tablet(tablet)),
                };
                take_metadata(cursor, &family.for_tablet(tablet))
            })?
            .ok_or(Error::Corrupt)?;
            views.insert(tablet, view);
        }
        if !references.is_empty() {
            return Err(Error::Corrupt);
        }
        let data = file.finish_marking()?;
        Ok(Self {
            metadata,
            data,
            publication: space,
            state: RwLock::new(State {
                candidates: views
                    .iter()
                    .filter_map(|(&id, v)| needs_history(v).then_some(id))
                    .collect(),
                views,
                uncertain: None,
            }),
        })
    }

    pub(crate) fn history_candidates(&self, after: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>> {
        use std::ops::Bound::*;
        let state = self.read_state()?;
        let candidates = &state.candidates;
        let start = after.map_or(Unbounded, Excluded);
        Ok(candidates
            .range((start, Unbounded))
            .chain(candidates.iter())
            .take(limit.min(candidates.len()))
            .copied()
            .collect())
    }

    pub fn data_file(&self) -> Result<&BlockFile> {
        let _state = self.read_state()?;
        Ok(&self.data)
    }

    fn read_state(&self) -> Result<std::sync::RwLockReadGuard<'_, State>> {
        let state = self.state.read().map_err(|_| Error::Fenced)?;
        if state.uncertain.is_some() || self.publication.is_poisoned() {
            return Err(Error::Fenced);
        }
        self.metadata.check_health()?;
        Ok(state)
    }

    pub(crate) fn pin(&self, tablet: TabletId) -> std::result::Result<Arc<TabletView>, crate::Error> {
        self.read_state()?.pin(tablet)
    }

    pub(crate) fn pin_with_metadata(
        &self,
        tablet: TabletId,
    ) -> std::result::Result<PhysicalTablet, crate::Error> {
        let _publish = self.publication()?;
        let view = self.pin(tablet)?;
        Ok(PhysicalTablet {
            view,
            snapshot: Arc::new(self.metadata.snapshot()?),
        })
    }

    pub(crate) fn pin_all(&self) -> std::result::Result<Vec<PhysicalTablet>, crate::Error> {
        let _publish = self.publication()?;
        let snapshot = Arc::new(self.metadata.snapshot()?);
        let state = self.read_state()?;
        Ok(state
            .views
            .values()
            .map(|view| PhysicalTablet {
                view: Arc::clone(view),
                snapshot: Arc::clone(&snapshot),
            })
            .collect())
    }

    pub(crate) fn pin_groups(
        &self,
        [data, index]: [Vec<TabletId>; 2],
    ) -> std::result::Result<[Vec<Arc<TabletView>>; 2], crate::Error> {
        let state = self.read_state()?;
        let pin = |tablets: Vec<TabletId>| {
            tablets
                .into_iter()
                .map(|tablet| state.pin(tablet))
                .collect::<std::result::Result<Vec<_>, _>>()
        };
        Ok([pin(data)?, pin(index)?])
    }

    pub(crate) fn update_metadata(
        &self,
        tablets: &[TabletId],
        update: impl FnOnce(&mut storage_metadata::Transaction<'_>) -> std::result::Result<(), crate::Error>,
    ) -> std::result::Result<(), crate::Error> {
        let mut publish = self.publication()?;
        let mut txn = self.metadata.begin()?;
        update(&mut txn)?;
        let changes = tablets
            .iter()
            .map(|&tablet| {
                let tables = self
                    .read_state()?
                    .views
                    .get(&tablet)
                    .map_or_else(Vec::new, |view| view.tables.clone());
                Ok((
                    tablet,
                    load_view(tablet, tables, |key| txn.get(&key.for_tablet(tablet)))?,
                ))
            })
            .collect::<Result<_>>()?;
        self.commit(txn, changes, &mut publish, None)?;
        Ok(())
    }

    // Serialize commits and paired snapshots. Pure view readers never wait
    // on a metadata transaction, including the file backend's sync.
    fn publication(&self) -> Result<std::sync::MutexGuard<'_, Space>> {
        let guard = self.publication.lock().map_err(|_| Error::Fenced)?;
        drop(self.read_state()?);
        Ok(guard)
    }

    fn write_state(&self) -> Result<std::sync::RwLockWriteGuard<'_, State>> {
        let state = self.state.write().map_err(|_| Error::Fenced)?;
        if state.uncertain.is_some() || self.publication.is_poisoned() {
            return Err(Error::Fenced);
        }
        Ok(state)
    }

    /// Select already durable tables together with associated tablet metadata.
    /// All changes to the reserved manifest keyspace go through this method.
    pub fn publish(
        &self,
        tablet: TabletId,
        expected: &[BlockObjectRef],
        tables: &[Arc<sstable::Sstable>],
        update_metadata: impl FnOnce(&mut storage_metadata::Transaction<'_>) -> storage_metadata::Result<()>,
    ) -> Result<()> {
        self.publish_group([(tablet, expected, tables)], update_metadata)
    }

    pub(crate) fn publish_group<'a>(
        &self,
        replacements: impl IntoIterator<Item = (TabletId, &'a [BlockObjectRef], &'a [Arc<sstable::Sstable>])>,
        update_metadata: impl FnOnce(&mut storage_metadata::Transaction<'_>) -> storage_metadata::Result<()>,
    ) -> Result<()> {
        let mut publish = self.publication()?;
        let mut delta = Delta::default();
        let mut changed = BTreeMap::new();
        let mut txn = self.metadata.begin()?;
        for (tablet, expected, tables) in replacements {
            if tablet.0 == 0 || changed.insert(tablet, tables).is_some() {
                return Err(Error::Corrupt);
            }
            let mut replacement = Vec::new();
            let mut ids = HashSet::new();
            for table in tables {
                let reference = table.reference();
                if table.tablet() != tablet
                    || !table.belongs_to(&self.data)
                    || !ids.insert(identity(reference))
                {
                    return Err(Error::Corrupt);
                }
                replacement.extend_from_slice(&reference.encode());
            }
            let key = Key::Manifest.for_tablet(tablet);
            let old = txn.get(&key)?;
            if decode(old.as_deref())?.as_slice() != expected {
                return Err(Error::Stale);
            }
            let prior = self.read_state()?.views.get(&tablet).cloned();
            delta.replace(prior.as_ref().map_or(&[], |v| v.tables.as_slice()), tables);
            if replacement.is_empty() {
                txn.delete(&key)?;
            } else {
                txn.put(&key, &replacement)?;
            }
        }
        update_metadata(&mut txn)?;
        let changes = changed
            .into_iter()
            .map(|(tablet, tables)| {
                Ok((
                    tablet,
                    load_view(tablet, tables.to_vec(), |key| txn.get(&key.for_tablet(tablet)))?,
                ))
            })
            .collect::<Result<_>>()?;
        let install = publish.prepare(&self.data, &mut txn, delta)?;
        self.commit(txn, changes, &mut publish, install)
    }

    pub(crate) fn reclaim(&self) -> Result<bool> {
        let mut publish = self.publication()?;
        if !publish.pending() {
            return Ok(false);
        }
        let mut txn = self.metadata.begin()?;
        let Some(install) = publish.reclaim(&self.data, &mut txn)? else {
            return Ok(false);
        };
        self.commit(txn, Vec::new(), &mut publish, Some(install))?;
        Ok(true)
    }
}

impl State {
    fn pin(&self, tablet: TabletId) -> std::result::Result<Arc<TabletView>, crate::Error> {
        self.views
            .get(&tablet)
            .cloned()
            .ok_or(crate::Error::UnregisteredTablet(tablet))
    }
}

impl Store {
    fn commit(
        &self,
        txn: storage_metadata::Transaction<'_>,
        changes: ViewChanges,
        space: &mut Space,
        install: Option<Install>,
    ) -> Result<()> {
        if let Err(error) = txn.commit() {
            if matches!(
                error,
                storage_metadata::Error::Conflict | storage_metadata::Error::TransactionAborted
            ) {
                return Err(error.into());
            }
            self.data.fence();
            self.write_state()?.uncertain = Some(changes);
            return Err(Error::CommitUnknown(Box::new(error.into())));
        }
        #[cfg(test)]
        if install.is_some() && INTERRUPT_AFTER_COMMIT.get() {
            std::process::exit(72);
        }
        if let Some(install) = install {
            space.install(&self.data, install)
        }
        let mut old = Vec::with_capacity(changes.len());
        let mut state = self.write_state()?;
        for (tablet, view) in changes {
            if view.as_deref().is_some_and(needs_history) {
                state.candidates.insert(tablet);
            } else {
                state.candidates.remove(&tablet);
            }
            old.push(match view {
                Some(view) => state.views.insert(tablet, view),
                None => state.views.remove(&tablet),
            });
        }
        drop(state);
        drop(old);
        Ok(())
    }
}

fn take_metadata(
    cursor: &mut std::iter::Peekable<storage_metadata::Cursor<'_>>,
    key: &[u8],
) -> storage_metadata::Result<Option<Vec<u8>>> {
    // A retired root can disappear before its other records are reclaimed.
    while cursor.peek().is_some_and(|entry| match entry {
        Ok((next, _)) => next.as_slice() <= key,
        Err(_) => true,
    }) {
        let (next, value) = cursor.next().unwrap()?;
        if next == key {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn load_view(
    tablet: TabletId,
    tables: Vec<Arc<sstable::Sstable>>,
    get: impl FnMut(Key) -> storage_metadata::Result<Option<Vec<u8>>>,
) -> Result<Option<Arc<TabletView>>> {
    TabletView::load(tablet, tables, get)
        .map(|view| view.map(Arc::new))
        .map_err(|error| match error {
            crate::Error::Store(error) => Error::Metadata(error),
            _ => Error::Corrupt,
        })
}

fn decode(bytes: Option<&[u8]>) -> Result<Vec<BlockObjectRef>> {
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    if bytes.is_empty() || !bytes.len().is_multiple_of(REFERENCE_SIZE) {
        return Err(Error::Corrupt);
    }
    let mut ids = HashSet::new();
    bytes
        .chunks_exact(REFERENCE_SIZE)
        .map(|entry| {
            let reference = BlockObjectRef::decode(entry)?;
            if !ids.insert(identity(reference)) {
                return Err(Error::Corrupt);
            }
            Ok(reference)
        })
        .collect()
}

fn identity(reference: BlockObjectRef) -> (u64, u64) {
    (reference.first.index(), reference.first.generation())
}

impl Store {
    // Copy IDs under the read lock. Allocation and IO must run outside it.
    pub(crate) fn view_batch(&self, after: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>> {
        use std::ops::Bound::*;
        let state = self.read_state()?;
        Ok(state
            .views
            .range((after.map_or(Unbounded, Excluded), Unbounded))
            .take(limit)
            .map(|(&id, _)| id)
            .collect())
    }
}
