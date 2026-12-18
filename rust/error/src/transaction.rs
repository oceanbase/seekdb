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

/// Outcomes that callers need to distinguish across storage implementations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Failure {
    #[error("invalid savepoint")]
    InvalidSavepoint,
    #[error("rollback required")]
    RollbackRequired,
    #[error("transaction commit outcome unknown")]
    CommitUnknown,
    #[error("write conflict")]
    Conflict,
    #[error("deadlock detected")]
    Deadlock,
    #[error("stale write")]
    StaleWrite,
    #[error("could not serialize access due to read/write dependencies among transactions")]
    Serialization,
    #[error("stale schema")]
    StaleSchema,
    #[error("duplicate key at batch offset {row}")]
    DuplicateKey { row: usize },
    #[error("read-only transaction")]
    ReadOnly,
    #[error("transaction timed out")]
    TimedOut,
    #[error("canceling statement due to statement timeout")]
    StatementTimedOut,
    #[error("canceling statement due to user request")]
    Cancelled,
}
