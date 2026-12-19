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
                let rec: &[u8; 24] = effect
                    .payload
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::InvalidExport)?;
                let tablet = TabletId(u64::from_be_bytes(rec[..8].try_into().unwrap()));
                if tablet.0 == 0 || rec[8..16] >= rec[16..] {
                    return Err(Error::InvalidExport);
                }
                if root != Some(tablet) {
                    if write.get(&Key::Root.for_tablet(tablet))?.is_none() {
                        continue;
                    }
                    root = Some(tablet);
                }
                link[8..].copy_from_slice(&rec[16..]);
                write.put(&link_key(tablet, &rec[8..16]), &link)?;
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
