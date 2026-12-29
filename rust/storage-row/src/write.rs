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

    /// Apply a projection after its base row passed write admission. An
    /// incomplete unique index arbitrates ownership against the latest view.
    fn write_projection(
        &self, tablet: TabletId, unique: bool, mutation: Mutation<'_>,
    ) -> Result<(), WriteFailure>;

    /// A write-only expression may be uncomputable until validation.
    fn defer_projection_error(&self, tablet: TabletId) -> error::Result<bool>;

    /// Serialize writers and check committed and transaction-local index
    /// entries before staging a constraint that can conflict across keys.
    fn check_index(
        &self, tablet: TabletId, conflict: &mut dyn FnMut(&[u8]) -> error::Result<bool>,
    ) -> Result<(), WriteFailure>;

    /// Permanent hidden keys share a durable database lease, even for private DDL.
    fn reserve_row_ids(&self, tablet: TabletId, count: NonZeroU64) -> error::Result<Range<u64>>;

    fn reserve_row_id(&self, tablet: TabletId) -> error::Result<u64> {
        Ok(self.reserve_row_ids(tablet, NonZeroU64::MIN)?.start)
    }

    /// Temporary tables use a private sequence.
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

    fn write_projection(
        &self, tablet: TabletId, unique: bool, mutation: Mutation<'_>,
    ) -> Result<(), WriteFailure> {
        (**self).write_projection(tablet, unique, mutation)
    }

    fn defer_projection_error(&self, tablet: TabletId) -> error::Result<bool> {
        (**self).defer_projection_error(tablet)
    }

    fn check_index(
        &self, tablet: TabletId, conflict: &mut dyn FnMut(&[u8]) -> error::Result<bool>,
    ) -> Result<(), WriteFailure> {
        (**self).check_index(tablet, conflict)
    }

    fn reserve_row_ids(&self, tablet: TabletId, count: NonZeroU64) -> error::Result<Range<u64>> {
        (**self).reserve_row_ids(tablet, count)
    }

    fn reserve_temporary_row_id(&self, tablet: TabletId) -> error::Result<u64> {
        (**self).reserve_temporary_row_id(tablet)
    }
}
