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

use std::sync::Arc;

use engine::StorageEngine;

mod mutations;
pub(crate) mod heap;
mod table;

pub(crate) use table::Table;

#[derive(Debug)]
pub(crate) enum Error {
    Unsupported,
    InvalidRow,
    RowTooLarge,
    Tablet(engine::TabletError),
    Transaction(engine::TransactionError),
    RowConflict(Option<engine::LockRelease>),
}

impl From<engine::TabletError> for Error {
    fn from(error: engine::TabletError) -> Self {
        match error {
            engine::TabletError::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(error),
        }
    }
}

/// Shared handle for user tables and their indexes.
#[derive(Clone)]
pub struct RowStore(Arc<StorageEngine>);

impl RowStore {
    pub fn new(engine: Arc<StorageEngine>) -> Self {
        Self(engine)
    }

    pub(crate) fn engine(&self) -> &Arc<StorageEngine> {
        &self.0
    }
}
