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

//! A heap UPDATE retires a locator and allocates a larger one. Keep the
//! versioned successor separate from indexes and their advisory scan order.

use super::{metadata::Key, Error, TabletStore};
use transaction::TabletId;

// A sequential heap rewrite allocates consecutive old and new locators.
// Store a run in a single effect so the WAL commit record is proportional
// to the number of discontinuities, not the number of updated rows.
pub(crate) fn stage_link(
    engine: &transaction::Engine,
    tx: &transaction::Transaction,
    statement: &transaction::Statement,
    tablet: TabletId,
    old: [u8; 8],
    new: [u8; 8],
) -> transaction::Result<()> {
    let mut record = [0; 26];
    record[..8].copy_from_slice(&tablet.0.to_be_bytes());
    record[8..16].copy_from_slice(&old);
    record[16..24].copy_from_slice(&new);
    record[24..].copy_from_slice(&1u16.to_be_bytes());
    engine.stage_mergeable_effect(tx, statement, tablet, super::effects::HEAP_LINK, &record, |prior| {
        let count = u16::from_be_bytes(prior[24..].try_into().ok()?);
        let old_start = u64::from_be_bytes(prior[8..16].try_into().ok()?);
        let new_start = u64::from_be_bytes(prior[16..24].try_into().ok()?);
        if prior[..8] != record[..8]
            || old_start.checked_add(u64::from(count))? != u64::from_be_bytes(old)
            || new_start.checked_add(u64::from(count))? != u64::from_be_bytes(new)
        {
            return None;
        }
        let mut joined = *prior;
        joined[24..].copy_from_slice(&count.checked_add(1)?.to_be_bytes());
        Some(joined)
    })
}

fn link_key(tablet: TabletId, old: &[u8]) -> [u8; 17] {
    let mut key = [0; 17];
    key[..9].copy_from_slice(&Key::HeapLink.for_tablet(tablet));
    key[9..].copy_from_slice(old);
    key
}

impl TabletStore {
    pub(crate) fn apply_heap_links<T: AsRef<[u8]>>(
        &self,
        effects: &[transaction::StorageEffect<T>],
        version: u64,
    ) -> Result<(), Error> {
        self.tables.update_metadata(|write| {
            let mut root = None;
            let mut link = [0; 16];
            link[..8].copy_from_slice(&version.to_be_bytes());
            for effect in effects {
                let rec: &[u8; 26] = effect
                    .payload
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::InvalidExport)?;
                let tablet = TabletId(u64::from_be_bytes(rec[..8].try_into().unwrap()));
                let old = u64::from_be_bytes(rec[8..16].try_into().unwrap());
                let new = u64::from_be_bytes(rec[16..24].try_into().unwrap());
                let count = u64::from(u16::from_be_bytes(rec[24..].try_into().unwrap()));
                if tablet.0 == 0 || old >= new || count == 0 || new.checked_add(count - 1).is_none()
                {
                    return Err(Error::InvalidExport);
                }
                if root != Some(tablet) {
                    if write.get(&Key::Root.for_tablet(tablet))?.is_none() {
                        continue;
                    }
                    root = Some(tablet);
                }
                for i in 0..count {
                    link[8..].copy_from_slice(&(new + i).to_be_bytes());
                    write.put(&link_key(tablet, &(old + i).to_be_bytes()), &link)?;
                }
            }
            Ok(())
        })
    }

    pub(crate) fn committed_heap_key(
        &self,
        tablet: TabletId,
        mut key: [u8; 8],
        version: u64,
    ) -> Result<[u8; 8], Error> {
        let snapshot = self.store.snapshot()?;
        while let Some(link) = snapshot.get(&link_key(tablet, &key))? {
            if link.len() != 16 || link[8..] <= key[..] {
                return Err(Error::InvalidExport);
            }
            if u64::from_be_bytes(link[..8].try_into().unwrap()) > version {
                break;
            }
            key.copy_from_slice(&link[8..]);
        }
        Ok(key)
    }
}
