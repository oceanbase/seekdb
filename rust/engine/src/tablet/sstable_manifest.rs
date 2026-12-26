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

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use storage::io::{BlockConfig, BlockError, BlockFile, BlockObjectRef, SpaceBudget, UnmarkedBlockFile};
use transaction::TabletId;

use super::{PinnedTable, metadata::Key, PhysicalTablet, TabletView};

mod allocation;
mod cache;
mod change;
pub(crate) use change::Change;
mod dependencies;
use allocation::{Space, Delta, Install};

const REFERENCE_SIZE: usize = 24;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("manifest metadata failure: {0}")]
    Metadata(#[from] crate::kv::Error),
    #[error("manifest storage failure: {0}")]
    Storage(#[from] storage::sstable::Error),
    #[error("corrupt manifest")]
    Corrupt,
    #[error("stale manifest")]
    Stale,
    #[error("manifest fenced")]
    Fenced,
    #[error("manifest commit outcome unknown: {0}")]
    CommitUnknown(#[source] Box<Error>),
}

impl From<BlockError> for Error {
    fn from(error: BlockError) -> Self {
        Self::Storage(error.into())
    }
}

type Result<T> = std::result::Result<T, Error>;
type ViewChanges = Vec<(TabletId, Option<Arc<TabletView>>)>;

pub(crate) struct Store {
    metadata: crate::kv::Store,
    data: BlockFile,
    publication: Arc<Mutex<Space>>,
    state: RwLock<State>,
}

fn needs_history(view: &TabletView) -> bool {
    match view.tables.as_slice() {
        [] => false,
        [one] => !one.is_single_version(),
        _ => true,
    }
}

struct State {
    // Derived from the transaction topology, never from a failed KV lookup.
    // Survives cache eviction until first physical publication or retirement.
    unmaterialized: std::collections::BTreeSet<TabletId>,
    views: cache::Cache,
    dependencies: dependencies::Dependencies,
    // Keep both generations alive when the result of a metadata commit is unknown.
    uncertain: Option<ViewChanges>,
}

/// The metadata owner holds the directory lock. Only the staging name
/// can contain a partially extended file after a crash. Never replace a
/// published file, even if its header is unreadable.
fn prepare_block_file(
    path: &Path,
    config: BlockConfig,
    budget: SpaceBudget,
    durability: file_io::DirectoryDurability,
    summary: &mut file_io::DirectorySyncSummary,
) -> std::result::Result<(), BlockError> {
    let parent = path.parent().ok_or(BlockError::InvalidInput("missing block directory"))?;
    match file_io::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let staging = path.with_added_extension("initializing");
            match file_io::remove_file(&staging) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            drop(UnmarkedBlockFile::open(&staging, config, budget, durability, summary)?);
            file_io::publish_file(&staging, path)?;
        }
        Err(error) => return Err(error.into()),
    }
    // The last process may have stopped between rename and directory sync.
    file_io::sync_directory_with(durability, parent, summary).map_err(|source| BlockError::DirectorySync {
        path: parent.to_owned(),
        source,
    })
}

impl Store {
    pub fn open(
        metadata: crate::kv::Store,
        path: &Path,
        config: BlockConfig,
        budget: SpaceBudget,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self> {
        let snapshot = metadata.snapshot()?;
        let live = snapshot.scan_keys(Key::Manifest.range())?.next().transpose()?.is_some();
        if !live && snapshot.get(allocation::HEADER)?.is_none() {
            prepare_block_file(path, config, budget, durability, summary)?;
        }
        let mut file = UnmarkedBlockFile::open_existing(path, config)?;
        let space = Space::open(&metadata, &snapshot, &mut file, live)?;
        let data = file.finish_marking()?;
        Ok(Self {
            metadata,
            data,
            publication: space,
            state: RwLock::new(State {
                unmaterialized: Default::default(),
                views: cache::Cache::new(16 << 20),
                dependencies: Default::default(),
                uncertain: None,
            }),
        })
    }

    pub(crate) fn history_candidates(&self, after: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>> {
        let snapshot = self.metadata.snapshot()?;
        scan_ids(&snapshot, Key::HistoryCandidate, after, None, limit)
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

    pub(crate) fn pin(&self, tablet: TabletId) -> std::result::Result<Arc<TabletView>, super::Error> {
        self.pin_with_private(tablet, || Ok(None))
    }

    pub(super) fn pin_with_private(
        &self,
        tablet: TabletId,
        private: impl FnOnce() -> std::result::Result<Option<Arc<TabletView>>, super::Error>,
    ) -> std::result::Result<Arc<TabletView>, super::Error> {
        if let Some(view) = self.read_state()?.views.get(tablet) {
            return Ok(view);
        }
        // A transaction-private view must never enter the shared cache.
        if let Some(view) = private()? {
            return Ok(view);
        }
        self.pin_existing(tablet)?.ok_or(super::Error::UnregisteredTablet(tablet))
    }

    fn open_tables(&self, tablet: TabletId, refs: &[BlockObjectRef]) -> Result<Vec<PinnedTable>> {
        let mut file = self.data.descriptor_source()?;
        refs.iter().map(|&r| {
            let table = PinnedTable::new(storage::sstable::Sstable::recover(&mut file, tablet, r)?);
            if table.has_pending() {
                self.bind_table(&table)?;
            }
            Ok(table)
        }).collect()
    }

    // The publication mutex pairs the snapshot and cache generation. No
    // cache lock spans IO. Racing first pins reuse the winner's identity.
    fn load(&self, tablet: TabletId, snapshot: &crate::kv::Snapshot) -> Result<Option<Arc<TabletView>>> {
        if let Some(view) = self.read_state()?.views.get(tablet) {
            return Ok(Some(view));
        }
        self.materialize(tablet, |k| snapshot.get(&k.for_tablet(tablet)))
    }

    pub(super) fn logical_only(&self, id: TabletId) -> Result<bool> {
        Ok(self.read_state()?.unmaterialized.contains(&id))
    }

    // Select topology and the KV generation under the same lock as a first
    // flush, so the caller cannot miss both the virtual and physical root.
    pub(super) fn registered_snapshot(&self, id: TabletId)
        -> std::result::Result<crate::kv::Snapshot, super::Error> {
        let _publish = self.publication()?;
        let snapshot = self.metadata.snapshot()?;
        if !self.logical_only(id)? && snapshot.get(&Key::Root.for_tablet(id))?.is_none() {
            return Err(super::Error::UnregisteredTablet(id));
        }
        Ok(snapshot)
    }

    pub(super) fn register_logical(&self, ids: &[TabletId], recovery: Option<&transaction::Recovery>)
        -> std::result::Result<(), super::Error> {
        let _publish = self.publication()?;
        let snapshot = self.metadata.snapshot()?;
        let mut missing = Vec::new();
        for &id in ids {
            if let Some(bytes) = snapshot.get(&Key::Root.for_tablet(id))? {
                super::TabletRoot::decode(id, &bytes)?;
                continue;
            }
            if snapshot.get(&Key::Retired.for_tablet(id))?.is_some() {
                if recovery.is_some() { continue; }
                return Err(super::Error::StaleRoot);
            }
            if let Some(recovery) = recovery {
                if recovery.requires_physical_root(id).map_err(super::Error::transaction)? {
                    return Err(super::Error::UnregisteredTablet(id));
                }
            }
            if snapshot.get(&Key::Manifest.for_tablet(id))?.is_some() {
                return Err(super::Error::Corrupt);
            }
            missing.push(id);
        }
        self.write_state()?.unmaterialized.extend(missing);
        Ok(())
    }

    fn materialize(&self, tablet: TabletId, mut get: impl FnMut(Key) -> crate::kv::Result<Option<Vec<u8>>>) -> Result<Option<Arc<TabletView>>> {
        let manifest = get(Key::Manifest)?;
        let tables = self.open_tables(tablet, &decode(manifest.as_deref())?)?;
        let mut view = load_view(tablet, tables, get)?;
        let mut old = Vec::new();
        let mut state = self.write_state()?;
        if view.is_none() && state.unmaterialized.contains(&tablet) {
            view = Some(Arc::new(TabletView::initial(tablet, None)));
        }
        state.views.replace(tablet, view.clone(), &mut old);
        state.views.trim(&mut old);
        Ok(view)
    }

    pub(crate) fn pin_existing(&self, tablet: TabletId) -> Result<Option<Arc<TabletView>>> {
        let _publish = self.publication()?;
        self.load(tablet, &self.metadata.snapshot()?)
    }

    pub(crate) fn pin_with_metadata(
        &self,
        tablet: TabletId,
    ) -> std::result::Result<PhysicalTablet, super::Error> {
        let _publish = self.publication()?;
        let snapshot = Arc::new(self.metadata.snapshot()?);
        let view = self.load(tablet, &snapshot)?.ok_or(super::Error::UnregisteredTablet(tablet))?;
        Ok(PhysicalTablet { view, snapshot })
    }

    // Only publications overlapping the replay suffix can suppress redo.
    // Earlier publications are certified by the selected checkpoint pages.
    pub(crate) fn recovery_coverage(&self, after: u64) -> Result<Vec<transaction::TabletPublication>> {
        let snapshot = self.metadata.snapshot()?;
        let mut roots = Vec::new();
        let mut range = Key::Replay.range();
        range.start = std::ops::Bound::Excluded(replay_key(after, TabletId(u64::MAX)).to_vec());
        for entry in snapshot.scan_keys(range)? {
            let key = entry?;
            let key: [u8;17] = key.try_into().map_err(|_| Error::Corrupt)?;
            let id = TabletId(u64::from_be_bytes(key[9..].try_into().unwrap()));
            let root = super::TabletStore::root_coverage(&snapshot,id).map_err(|_| Error::Corrupt)?
                .ok_or(Error::Corrupt)?;
            if replay_key(root.replay_lsn,id) != key { return Err(Error::Corrupt); }
            roots.push(root);
        }
        Ok(roots)
    }

    pub(crate) fn bind_pending(&self, reader: &transaction::Reader) -> Result<()> {
        let _publish = self.publication()?;
        let deps = dependencies::Dependencies::recover(&self.metadata.snapshot()?, reader)?;
        let mut state = self.write_state()?;
        for view in state.views.views() {
            for table in &view.tables { deps.bind_cached(table)?; }
        }
        state.dependencies = deps;
        Ok(())
    }

    pub(crate) fn validate_live_tablets(&self, recovery: &transaction::Recovery)
        -> std::result::Result<(), super::Error> {
        let snapshot = self.metadata.snapshot()?;
        for id in recovery.live_tablets() {
            if snapshot.get(&Key::Root.for_tablet(id))?.is_none() && !self.logical_only(id)? {
                return Err(super::Error::UnregisteredTablet(id));
            }
        }
        Ok(())
    }

    pub(crate) fn pin_all(&self) -> std::result::Result<Vec<PhysicalTablet>, super::Error> {
        let _publish = self.publication()?;
        let snapshot = Arc::new(self.metadata.snapshot()?);
        let mut ids = scan_ids(&snapshot, Key::Root, None, None, usize::MAX)?;
        ids.extend(self.read_state()?.unmaterialized.iter().copied());
        ids.sort_unstable();
        let mut result = Vec::with_capacity(ids.len());
        for group in ids.chunks(256) {
            for view in self.batch(&snapshot,group)? {
                result.push(PhysicalTablet { view: view.ok_or(Error::Corrupt)?, snapshot: snapshot.clone() });
            }
        }
        Ok(result)
    }

    pub(crate) fn pin_batch(&self, ids: &[TabletId]) -> Result<Vec<Option<Arc<TabletView>>>> {
        let _publish = self.publication()?;
        self.batch(&self.metadata.snapshot()?, ids)
    }

    // Dense requests share a bounded range scan per family. Never scan
    // through a gap in a sparse request or load unrelated tablet roots.
    fn batch(&self, snapshot: &crate::kv::Snapshot, ids: &[TabletId]) -> Result<Vec<Option<Arc<TabletView>>>> {
        use std::ops::Bound::Included;
        let mut views: Vec<_> = {
            let state = self.read_state()?;
            ids.iter().map(|&id| state.views.get(id)).collect()
        };
        let mut start = 0;
        while start < ids.len() {
            if views[start].is_some() {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < ids.len() && views[end].is_none() && ids[end-1].0.checked_add(1) == Some(ids[end].0) {
                end += 1;
            }
            if end == start + 1 {
                views[start] = self.load(ids[start],snapshot)?;
            } else {
                let mut values = BTreeMap::new();
                for family in [Key::Root, Key::Manifest, Key::HistoryFloor, Key::MajorBaseline] {
                    let range = crate::kv::Range {
                        start: Included(family.for_tablet(ids[start]).to_vec()),
                        end: Included(family.for_tablet(ids[end-1]).to_vec()),
                    };
                    for entry in snapshot.scan(range)? {
                        let (key,value) = entry?;
                        let id = family.tablet(&key).ok_or(Error::Corrupt)?;
                        values.insert((family as u8,id), value);
                    }
                }
                for i in start..end {
                    let id = ids[i];
                    views[i] = self.materialize(id, |family| match family {
                        Key::Root | Key::Manifest | Key::HistoryFloor | Key::MajorBaseline =>
                            Ok(values.remove(&(family as u8,id))),
                        _ => snapshot.get(&family.for_tablet(id)),
                    })?;
                }
            }
            start = end;
        }
        Ok(views)
    }

    pub(crate) fn pin_groups(
        &self,
        [data, index]: [Vec<TabletId>; 2],
    ) -> std::result::Result<[Vec<Arc<TabletView>>; 2], super::Error> {
        let _publish = self.publication()?;
        let snapshot = self.metadata.snapshot()?;
        let pin = |tablets: Vec<TabletId>| {
            tablets.into_iter().map(|id| {
                self.load(id, &snapshot)?.ok_or(super::Error::UnregisteredTablet(id))
            }).collect::<std::result::Result<Vec<_>, _>>()
        };
        Ok([pin(data)?, pin(index)?])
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

    pub(crate) fn publish(&self, change: Change) -> Result<()> {
        self.publish_group([change])
    }

    pub(crate) fn publish_group(&self, updates: impl IntoIterator<Item = Change>) -> Result<()> {
        self.publish_with(updates, |_| Ok(()))
    }

    /// The publication mutex protects both generation checks and installation.
    /// Extra records (e.g. restored column sums) share the same durable commit.
    pub(crate) fn publish_with(
        &self,
        updates: impl IntoIterator<Item = Change>,
        extra: impl FnOnce(&mut crate::kv::Transaction<'_>) -> crate::kv::Result<()>,
    ) -> Result<()> {
        self.publish_inner(updates, extra, false)
    }

    // An offline installer has no transaction reader yet. Publish durable
    // dependency edges now and bind them when the new store opens for replay.
    pub(super) fn install_image(
        &self, view: TabletView,
        extra: impl FnOnce(&mut crate::kv::Transaction<'_>) -> crate::kv::Result<()>,
    ) -> Result<()> {
        self.publish_inner([Change::Create(view)], extra, true)
    }

    fn publish_inner(
        &self, updates: impl IntoIterator<Item = Change>,
        extra: impl FnOnce(&mut crate::kv::Transaction<'_>) -> crate::kv::Result<()>,
        offline: bool,
    ) -> Result<()> {
        let mut publish = self.publication()?;
        let mut txn = self.metadata.begin()?;
        let mut delta = Delta::default();
        let updates = updates.into_iter();
        let mut changes = Vec::with_capacity(updates.size_hint().0);
        let mut seen = HashSet::with_capacity(changes.capacity());
        for update in updates {
            let id = update.id();
            if id.0 == 0 || !seen.insert(id.0) {
                return Err(Error::Corrupt);
            }
            update.stage(self, &mut txn, &mut delta, &mut changes)?;
        }
        extra(&mut txn)?;
        let dependencies = dependencies::Changes::stage(&self.metadata, &mut txn, &delta, offline)?;
        let install = publish.prepare(&self.data, &mut txn, delta)?;
        self.commit(txn, changes, &mut publish, install, dependencies)
    }

    pub(crate) fn reclaim(&self) -> Result<bool> {
        // A long reader can release a large working set after the last
        // insertion. Use the existing maintenance pass to resume trimming.
        let mut old = Vec::new();
        self.write_state()?.views.trim(&mut old);
        drop(old);
        let mut publish = self.publication()?;
        if !publish.pending() {
            return Ok(false);
        }
        let mut txn = self.metadata.begin()?;
        let Some(install) = publish.reclaim(&self.data, &mut txn)? else {
            return Ok(false);
        };
        self.commit(txn, Vec::new(), &mut publish, Some(install), Default::default())?;
        Ok(true)
    }
}

impl Store {
    fn commit(
        &self,
        txn: crate::kv::Transaction<'_>,
        changes: ViewChanges,
        space: &mut Space,
        install: Option<Install>,
        deps: dependencies::Changes,
    ) -> Result<()> {
        if let Err(error) = txn.commit() {
            if matches!(
                error,
                crate::kv::Error::Conflict | crate::kv::Error::TransactionAborted
            ) {
                return Err(error.into());
            }
            self.data.fence();
            self.write_state()?.uncertain = Some(changes);
            return Err(Error::CommitUnknown(Box::new(error.into())));
        }
        if let Some(install) = install {
            space.install(&self.data, install)
        }
        let mut old = Vec::with_capacity(changes.len());
        let mut state = self.write_state()?;
        state.dependencies.apply(deps);
        for (tablet, view) in changes {
            state.unmaterialized.remove(&tablet);
            state.views.replace(tablet, view, &mut old);
            state.views.trim(&mut old);
        }
        drop(state);
        drop(old);
        Ok(())
    }
}

fn replay_key(lsn: u64, tablet: TabletId) -> [u8;17] {
    let mut key = [Key::Replay as u8;17];
    key[1..9].copy_from_slice(&lsn.to_be_bytes());
    key[9..].copy_from_slice(&tablet.0.to_be_bytes());
    key
}

fn scan_ids(snapshot: &crate::kv::Snapshot, key: Key, after: Option<TabletId>, through: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>> {
    use std::ops::Bound::{Excluded, Included};
    let mut range = key.range();
    if let Some(id) = after { range.start = Excluded(key.for_tablet(id).to_vec()); }
    if let Some(id) = through { range.end = Included(key.for_tablet(id).to_vec()); }
    snapshot.scan_keys(range)?.take(limit).map(|k| key.tablet(&k?).ok_or(Error::Corrupt)).collect()
}

fn load_view(
    tablet: TabletId,
    tables: Vec<PinnedTable>,
    get: impl FnMut(Key) -> crate::kv::Result<Option<Vec<u8>>>,
) -> Result<Option<Arc<TabletView>>> {
    TabletView::load(tablet, tables, get)
        .map(|view| view.map(Arc::new))
        .map_err(|error| match error {
            super::Error::Store(error) => Error::Metadata(error),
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
    pub(crate) fn view_batch(&self, after: Option<TabletId>, limit: usize) -> Result<Vec<TabletId>> {
        scan_ids(&self.metadata.snapshot()?, Key::Manifest, after, None, limit)
    }
}
