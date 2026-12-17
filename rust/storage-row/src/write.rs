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

/// Writes belong to one active statement. The caller owns its lifetime and retries.
pub trait StatementWrite {
    /// Low 32 bits of the writer's exposed transaction ID for row versions.
    fn writer_xid(&self) -> u32;

    /// Stage a base row or an index entry in the same statement.
    fn write(&self, target: WriteTarget, mutation: Mutation<'_>) -> Result<(), WriteFailure>;

    /// Allocate a hidden row key, including for a tablet staged by this transaction.
    fn reserve_row_id(&self, tablet: TabletId) -> error::Result<u64>;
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

    fn reserve_row_id(&self, tablet: TabletId) -> error::Result<u64> {
        (**self).reserve_row_id(tablet)
    }
}
