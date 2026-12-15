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

use transaction::TabletId;

#[derive(Clone, Copy)]
pub(super) enum Key {
    Root = 0,
    HistoryFloor = 3,
    Retired = 5,
    BackfillAttempt = 6,
    Sequence = 7,
    MajorSum = 8,
    MajorBaseline = 9,
    Manifest = 10,
    Recovery = 11,
    // 12..=15 belong to the allocation map.
    HistoryCandidate = 16,
    Dependency = 17,
    CheckpointPage = 18,
    Replay = 19,
    Pending = 20,
    Decision = 21,
}

const _: () = assert!(Key::Decision as u8 == tablet_metadata::LAST_FAMILY);

impl Key {
    /// Includes all tablet metadata families, even before the first root exists.
    pub(super) fn storage_range() -> crate::kv::Range {
        use std::ops::Bound::{Excluded, Included};
        crate::kv::Range {
            start: Included(vec![Self::Root as u8]),
            end: Excluded(vec![1 + Self::Recovery as u8]),
        }
    }

    pub(super) fn for_tablet(self, tablet: TabletId) -> [u8; 9] {
        tablet_prefix(self as u8, tablet)
    }

    pub(super) fn range(self) -> crate::kv::Range {
        crate::kv::Range::prefix(&[self as u8])
    }

    pub(super) fn tablet(self, key: &[u8]) -> Option<TabletId> {
        let (kind, id) = key.split_first()?;
        if *kind != self as u8 {
            return None;
        }
        Some(TabletId(u64::from_be_bytes(id.try_into().ok()?)))
    }
}

pub(super) fn tablet_prefix(kind: u8, tablet: TabletId) -> [u8; 9] {
    let mut key = [kind; 9];
    key[1..].copy_from_slice(&tablet.0.to_be_bytes());
    key
}
