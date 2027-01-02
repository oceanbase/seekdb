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

//! Physical identities and version tags shared by in-memory and persisted rows.

use std::{num::NonZeroU64, ops::Bound, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TabletId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TxId(pub u64);

/// The Tablet and table schema used to plan a write or a row lock.
#[derive(Clone, Copy, Debug)]
pub struct WriteTarget {
    pub tablet: TabletId,
    pub schema_version: Option<NonZeroU64>,
}

impl From<TabletId> for WriteTarget {
    fn from(tablet: TabletId) -> Self {
        Self { tablet, schema_version: None }
    }
}

pub struct ScanRange<'a> {
    pub lower: Bound<&'a [u8]>,
    pub upper: Bound<&'a [u8]>,
    pub reverse: bool,
    pub limit: usize,
}

/// A tablet row payload suitable for physical materialization.
#[derive(Debug, PartialEq, Eq)]
pub enum FrozenTabletData {
    Value(Arc<[u8]>),
    /// Assigned columns and the typed rowkey. The pinned storage root supplies the predecessor.
    Delta(Arc<[u8]>),
    /// Assigned columns and the typed rowkey. An older version in this export supplies missing fields.
    Sparse(Arc<[u8]>),
    /// The lossless storage rowkey of the deleted value.
    Delete(Arc<[u8]>),
}

impl FrozenTabletData {
    pub fn payload(&self) -> &[u8] {
        match self {
            Self::Value(value) | Self::Delta(value) | Self::Sparse(value) | Self::Delete(value) => {
                value
            }
        }
    }
}

/// The MVCC identity stored alongside a frozen row's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrozenRowVersion {
    /// The final write for this key at commit. Supersedes every earlier statement.
    Committed {
        version: u64,
    },
    /// A flushed statement resolved independently of other writes at the same commit.
    Resolved {
        version: u64,
        sequence: u64,
    },
    Pending {
        transaction: TxId,
        sequence: u64,
    },
}

impl FrozenRowVersion {
    /// Order visible versions of one key. A final image supersedes every
    /// statement from that commit. Pending writes still require a decision.
    pub fn committed_order(self) -> Option<(u64, u64)> {
        match self {
            Self::Committed { version } => Some((version, u64::MAX)),
            Self::Resolved { version, sequence } => Some((version, sequence)),
            Self::Pending { .. } => None,
        }
    }
}
