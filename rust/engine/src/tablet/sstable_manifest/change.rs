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

//! Derive all durable tablet records from one pair of published generations.

use super::*;
use crate::tablet::{Backfill, TabletRoot};
use crate::kv::Transaction;

pub(crate) enum Change {
    /// WAL replay may encounter a root that is already further ahead.
    Register(TabletId, Option<Backfill>),
    Replace(Arc<TabletView>, TabletView),
    Retire(Arc<TabletView>),
}

impl Change {
    pub(super) fn id(&self) -> TabletId {
        match self {
            Self::Register(id, _) => *id,
            Self::Replace(old, _) | Self::Retire(old) => old.tablet,
        }
    }

    pub(super) fn stage(
        self,
        store: &Store,
        txn: &mut Transaction<'_>,
        delta: &mut Delta,
        changes: &mut ViewChanges,
    ) -> Result<()> {
        let id = self.id();
        let (old, next) = match self {
            Self::Register(_, backfill) => {
                if let Some(bytes) = existing_root(txn, id)? {
                    let root = TabletRoot::decode(id, &bytes).map_err(|_| Error::Corrupt)?;
                    if backfill.is_some() && root.backfill.is_none() {
                        return Err(Error::Stale);
                    }
                    return Ok(());
                }
                (
                    None,
                    Some(TabletView::initial(id, backfill)),
                )
            }
            Self::Replace(old, next) => (Some(old), Some(next)),
            Self::Retire(old) => (Some(old), None),
        };

        // The input Arc prevents eviction. A different identity also catches
        // a coverage-only publication that kept the same SSTable references.
        if let Some(prior) = &old {
            if !store
                .read_state()?
                .views
                .get(id)
                .is_some_and(|v| Arc::ptr_eq(&v, prior))
            {
                return Err(Error::Stale);
            }
        }
        if let Some(view) = &next {
            if view.tablet != id || view.validate().is_err() {
                return Err(Error::Corrupt);
            }
        }
        let prior = old.as_deref();
        let after = next.as_ref();
        let before_tables = prior.map_or(&[][..], |v| &v.tables);
        let after_tables = after.map_or(&[][..], |v| &v.tables);
        if before_tables.len() != after_tables.len()
            || !before_tables
                .iter()
                .zip(after_tables)
                .all(|(a, b)| a.same_root(b))
        {
            write_manifest(txn, &store.data, id, after_tables)?;
            delta.replace(before_tables, after_tables);
        }
        // A virtual base has no durable Root, even when only a local
        // attribute changes in the first publication.
        let durable = if store.logical_only(id)? { None } else { prior };
        write_metadata(txn, id, durable, after)?;
        if prior.is_some() && durable.is_none() && after.is_none() {
            txn.put(&Key::Retired.for_tablet(id), &[])?;
        }
        changes.push((id, next.map(Arc::new)));
        Ok(())
    }
}

fn existing_root(txn: &Transaction<'_>, id: TabletId) -> Result<Option<Vec<u8>>> {
    if txn.get(&Key::Retired.for_tablet(id))?.is_some() {
        return Err(Error::Stale);
    }
    Ok(txn.get(&Key::Root.for_tablet(id))?)
}

fn write_manifest(
    txn: &mut Transaction<'_>,
    file: &BlockFile,
    id: TabletId,
    tables: &[PinnedTable],
) -> Result<()> {
    let key = Key::Manifest.for_tablet(id);
    if tables.is_empty() {
        txn.erase(&key)?;
    } else {
        let mut bytes = Vec::with_capacity(tables.len() * REFERENCE_SIZE);
        let mut seen = HashSet::with_capacity(tables.len());
        for table in tables {
            let reference = table.reference();
            if table.tablet() != id || !table.belongs_to(file) || !seen.insert(identity(reference))
            {
                return Err(Error::Corrupt);
            }
            bytes.extend_from_slice(&reference.encode());
        }
        txn.put(&key, &bytes)?;
    }
    Ok(())
}

fn write_metadata(
    txn: &mut Transaction<'_>,
    id: TabletId,
    old: Option<&TabletView>,
    next: Option<&TabletView>,
) -> Result<()> {
    let root = |v: &TabletView| TabletRoot {
        coverage: v.coverage,
        backfill: v.backfill,
    };
    if old.map(root) != next.map(root) {
        let key = Key::Root.for_tablet(id);
        match next {
            Some(v) => txn.put(&key, &root(v).encode())?,
            None => {
                txn.erase(&key)?;
                txn.put(&Key::Retired.for_tablet(id), &[])?;
            }
        }
    }
    let building = |view: &TabletView| view.backfill.is_some_and(Backfill::is_pending);
    if old.is_some_and(building) != next.is_some_and(building) {
        let key = Key::BuildingIndex.for_tablet(id);
        if next.is_some_and(building) {
            txn.put(&key, &[])?;
        } else {
            txn.erase(&key)?;
        }
    }
    // Retirement leaves auxiliary records for bounded cleanup under the tombstone.
    if let Some(view) = next {
        if view.history_floor != old.map_or(0, |v| v.history_floor) {
            txn.put(
                &Key::HistoryFloor.for_tablet(id),
                &view.history_floor.to_be_bytes(),
            )?;
        }
        if view.major_baseline != old.and_then(|v| v.major_baseline) {
            let version = view.major_baseline.ok_or(Error::Corrupt)?;
            txn.put(&Key::MajorBaseline.for_tablet(id), &version.to_be_bytes())?;
        }
    }
    let attempt = next.and_then(|v| v.attempt);
    if old.and_then(|v| v.attempt) != attempt {
        let key = Key::BackfillAttempt.for_tablet(id);
        if let Some(a) = attempt {
            txn.put(&key, &a.encode())?;
        } else if !txn.delete(&key)? {
            return Err(Error::Corrupt);
        }
    }
    let lsn = |v: &TabletView| v.coverage.map(|c| c.replay_lsn);
    let from = old.and_then(lsn);
    let to = next.and_then(lsn);
    if from != to {
        if let Some(pos) = from {
            if !txn.delete(&replay_key(pos, id))? {
                return Err(Error::Corrupt);
            }
        }
        if let Some(pos) = to {
            txn.put(&replay_key(pos, id), &[1])?;
        }
    }
    let candidate = next.is_some_and(needs_history);
    if old.is_some_and(needs_history) != candidate {
        let key = Key::HistoryCandidate.for_tablet(id);
        if candidate {
            txn.put(&key, &[1])?;
        } else {
            txn.erase(&key)?;
        }
    }
    Ok(())
}
