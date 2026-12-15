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

//! Layouts share the metadata tablet's ordinary MVCC, WAL and checkpoint.
//! Keys 0..=2 belong to application metadata. Tablet IDs identify incarnations.

use storage_row::Layout;
use crate::{Mutation, Snapshot, TabletId, Transaction};

use crate::{Error, StorageEngine, METADATA_TABLET};


impl StorageEngine {
    /// Stage alongside catalog publication or retirement in the same DDL transaction.
    pub fn stage_layout(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        layout: Option<&Layout>,
    ) -> Result<(), Error> {
        if tablet.0 <= METADATA_TABLET.0 {
            return Err(Error::InvalidTabletEffect);
        }
        let key = crate::tablet::layout_key(tablet);
        let value = layout.map(Layout::encode);
        let mutation = match value.as_deref() {
            Some(bytes) if bytes.len() <= crate::tablet::MAX_ROW_BYTES => {
                Mutation::put(&key, bytes)
            }
            Some(_) => return Err(Error::InvalidTabletEffect),
            None => Mutation::delete_storage_key(&key),
        };
        let stmt = self
            .engine
            .begin_statement(&tx.0)
            .map_err(Error::transaction)?;
        let written = self
            .engine
            .write_statement_batch(&tx.0, &stmt, METADATA_TABLET, &[mutation]);
        let end = self.engine.end_statement(&tx.0, &stmt, written.is_err());
        written.map_err(Error::transaction)?;
        end.map_err(Error::transaction).inspect(|_| crate::catalog_step("layout"))
    }

    /// Read with the job's pinned snapshot. The returned description owns its bytes.
    pub fn physical_layout(
        &self,
        tablet: TabletId,
        snapshot: &Snapshot,
    ) -> Result<Option<Layout>, Error> {
        self.tablets.read_layout(METADATA_TABLET, tablet, &snapshot.view).map_err(Error::Tablet)
    }
}
