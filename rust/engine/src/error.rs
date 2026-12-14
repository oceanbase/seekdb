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

//! Failures visible to storage clients. Keep retry and commit decisions typed.
use std::io;
use std::sync::Arc;

use crate::{TabletError, TabletId};

/// Only actionable transaction outcomes form part of the client contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionError {
    InvalidSavepoint,
    RollbackRequired,
    CommitUnknown,
    Conflict,
    Deadlock,
    StaleWrite,
    StaleSchema,
    DuplicateKey { row: usize },
    ReadOnly,
    TimedOut,
    Fenced,
    SnapshotExpired,
    PhysicalMergeRequired,
    CheckpointRowsPending,
    EffectsPending,
    ApplyPending,
    Internal(Arc<str>),
}

impl TransactionError {
    pub(super) fn classify(error: transaction::Error) -> Self {
        use transaction::Error as Source;
        match error {
            Source::InvalidSavepoint => Self::InvalidSavepoint,
            Source::RollbackRequired => Self::RollbackRequired,
            Source::CommitUnknown => Self::CommitUnknown,
            Source::Conflict => Self::Conflict,
            Source::Deadlock => Self::Deadlock,
            Source::StaleWrite => Self::StaleWrite,
            Source::StaleSchema => Self::StaleSchema,
            Source::DuplicateKey { row } => Self::DuplicateKey { row },
            Source::ReadOnly => Self::ReadOnly,
            Source::TimedOut => Self::TimedOut,
            Source::Fenced => Self::Fenced,
            Source::SnapshotExpired => Self::SnapshotExpired,
            Source::PhysicalMergeRequired => Self::PhysicalMergeRequired,
            Source::CheckpointRowsPending => Self::CheckpointRowsPending,
            Source::EffectsPending => Self::EffectsPending,
            Source::Wal(wal::Error::ApplyPending) => Self::ApplyPending,
            other => Self::Internal(format!("{other:?}").into()),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync(file_io::DirectorySyncError),
    Wal(String),
    ApplyPending,
    Transaction(TransactionError),
    Tablet(TabletError),
    TabletWalMismatch {
        tablet: TabletId,
        from_exclusive: u64,
        through: u64,
        replay_lsn: u64,
    },
    MissingWal,
    InvalidTabletEffect,
    CommitUnknown(Box<Error>),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Error {
    pub(super) fn wal(error: wal::Error) -> Self {
        match error {
            wal::Error::ApplyPending => Self::ApplyPending,
            _ => Self::Wal(error.to_string()),
        }
    }

    pub(super) fn transaction(error: transaction::Error) -> Self {
        Self::Transaction(TransactionError::classify(error))
    }
}

impl From<crate::kv::Error> for Error {
    fn from(error: crate::kv::Error) -> Self {
        Self::Tablet(error.into())
    }
}
