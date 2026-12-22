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

use crate::{Mutation, TabletId, WriteTarget};
use std::{num::NonZeroU64, ops::Range};

/// Writes belong to one active statement. The caller owns its lifetime and retries.
pub trait StatementWrite {
    /// Low 32 bits of the writer's exposed transaction ID for row versions.
    fn writer_xid(&self) -> u32;

    /// Stage a base row or an index entry in the same statement.
    fn write(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), WriteFailure>;

    /// Serialize writers and check committed and transaction-local index
    /// entries before staging a constraint that can conflict across keys.
    fn check_index(
        &self, tablet: TabletId, conflict: &mut dyn FnMut(&[u8]) -> error::Result<bool>,
    ) -> Result<(), WriteFailure>;

    /// Finish one logical update staged as a deletion and an insertion.
    /// Both physical keys are in the same heap and statement.
    fn record_heap_update(&self, tablet: TabletId, old: [u8; 8], new: [u8; 8], same_index_keys: bool) -> error::Result<()>;

    /// Permanent hidden keys share a durable instance lease, even for private DDL.
    fn reserve_row_ids(&self, count: NonZeroU64) -> error::Result<Range<u64>>;

    fn reserve_row_id(&self) -> error::Result<u64> {
        Ok(self.reserve_row_ids(NonZeroU64::MIN)?.start)
    }

    /// Temporary heaps place rows at specific page offsets in a private sequence.
    fn reserve_temporary_row_id(&self, tablet: TabletId) -> error::Result<u64>;
}

#[derive(Debug)]
pub enum WriteFailure {
    /// The row layer knows which index was being written.
    DuplicateKey,
    /// Preserve the typed failure, including any lock-release notification.
    Storage(error::Error),
}

impl<W: StatementWrite + ?Sized> StatementWrite for &W {
    fn writer_xid(&self) -> u32 {
        (**self).writer_xid()
    }

    fn write(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), WriteFailure> {
        (**self).write(target, mutation)
    }

    fn check_index(
        &self, tablet: TabletId, conflict: &mut dyn FnMut(&[u8]) -> error::Result<bool>,
    ) -> Result<(), WriteFailure> {
        (**self).check_index(tablet, conflict)
    }

    fn record_heap_update(&self, tablet: TabletId, old: [u8; 8], new: [u8; 8], same_index_keys: bool) -> error::Result<()> {
        (**self).record_heap_update(tablet, old, new, same_index_keys)
    }

    fn reserve_row_ids(&self, count: NonZeroU64) -> error::Result<Range<u64>> {
        (**self).reserve_row_ids(count)
    }

    fn reserve_temporary_row_id(&self, tablet: TabletId) -> error::Result<u64> {
        (**self).reserve_temporary_row_id(tablet)
    }
}
