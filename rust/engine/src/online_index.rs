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

//! Write-only indexes live outside the planning catalog until publication.

use crate::{
    Mutation, Statement, StorageEngine, TabletError, TabletId, Transaction, TransactionError, WriteTarget,
};
use catalog_storage::OnlineIndex;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};
use storage_row::{Dml, RowData};

#[derive(Default)]
pub(crate) struct Builds {
    tables: RwLock<BTreeMap<TabletId, Arc<Build>>>,
}

struct Build {
    online: OnlineIndex,
    output: Arc<crate::tablet::index::PrivateIndex>,
    revision: NonZeroU64,
    candidates_written: AtomicU64,
}

pub(crate) struct Registration<'a> {
    builds: &'a Builds,
    source: TabletId,
    build: Arc<Build>,
}

impl Registration<'_> {
    pub(crate) fn generation(&self) -> u64 {
        self.build.candidates_written.load(Ordering::Acquire)
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut tables = self.builds.tables.write().unwrap();
        tables.remove(&self.source);
    }
}

impl StorageEngine {
    pub(crate) fn register_index<'a>(
        &'a self,
        tx: &Transaction,
        source: TabletId,
        index: TabletId,
        revision: NonZeroU64,
        online: OnlineIndex,
    ) -> error::Result<Registration<'a>> {
        if let Some(changes) = online.candidates {
            self.reserve_index(tx, changes)?;
        }
        let output =
            tx.1.private_index(online.candidates.unwrap_or(index))
                .ok_or(crate::Error::InvalidTabletEffect)?;
        let relation = online.lock.id;
        let build = Arc::new(Build {
            online,
            output,
            revision,
            candidates_written: AtomicU64::new(0),
        });
        {
            let mut tables = self.indexes.tables.write().unwrap();
            let std::collections::btree_map::Entry::Vacant(slot) = tables.entry(source) else {
                return Err(TransactionError::Outcome(error::transaction::Failure::Conflict).into());
            };
            slot.insert(build.clone());
        }
        let registration = Registration {
            builds: &self.indexes,
            source,
            build,
        };
        // Writers that missed this registration have already acquired the
        // base tablet. Their decisions must precede the source snapshot.
        self.engine
            .wait_for_index_writers(&tx.0, source, relation)
            .map_err(TransactionError::classify)?;
        Ok(registration)
    }

    pub(crate) fn write_with_indexes(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
        write_base: impl FnOnce() -> Result<(), TabletError>,
    ) -> Result<(), TabletError> {
        if target.schema_version.is_none() {
            return write_base();
        }
        // Pair the base admission with the applicable projection. Unregister
        // may now run before this writer commits, but cannot take its Arc.
        let build = {
            let tables = self.indexes.tables.read().unwrap();
            write_base()?;
            tables.get(&target.tablet).cloned()
        };
        let Some(build) = build else { return Ok(()) };
        if target.schema_version >= Some(build.revision) {
            return Ok(());
        }
        // A failed build can stop accepting writes immediately. Keep its
        // root until every writer that used it has committed or aborted.
        tx.1.keep_index(&build.output);
        let key = mutation.key();
        let merged;
        let (before, after) = match (mutation.dml(), mutation.data()) {
            (Some(Dml::Insert), RowData::Value(row)) => (None, Some(row)),
            (Some(Dml::Delete { before }), _) => (Some(before), None),
            (Some(Dml::Update { before }), RowData::Value(row)) => (Some(before), Some(row)),
            (Some(Dml::UpdateColumns { before }), RowData::Value(delta))
            | (Some(Dml::Update { before }), RowData::Delta(delta)) => {
                merged = transaction::apply_column_delta(before, delta).map_err(TabletError::transaction)?;
                (Some(before), Some(merged.as_slice()))
            }
            _ => return Err(TabletError::InvalidExport),
        };
        let write = |tablet, change| {
            self.engine
                .write_index_projection(&tx.0, &statement.0, tablet, change)
                .map_err(TabletError::transaction)
        };
        let project = |row| (build.online.project)(key, row);
        if let Some(changes) = build.online.candidates {
            // Do not arbitrate an unvalidated unique key or reject a row on
            // expression failure. Keep the last candidate for each primary,
            // including deletions, under normal statement undo and commit.
            let mut value = Vec::new();
            if let Some(row) = after {
                match project(row) {
                    Ok(entries) => {
                        for entry in entries {
                            crate::tablet::backfill_log::encode_row(
                                &mut value,
                                &entry.key,
                                entry.value_or(key),
                            );
                        }
                    }
                    Err(_) => value.push(0),
                }
            }
            write(changes, Mutation::put(key, &value))?;
            build.candidates_written.fetch_add(1, Ordering::Release);
            return Ok(());
        }
        let old = before
            .map(project)
            .transpose()
            .map_err(|_| TabletError::InvalidExport)?
            .unwrap_or_default();
        let new = after
            .map(project)
            .transpose()
            .map_err(|_| TabletError::InvalidExport)?
            .unwrap_or_default();
        for entry in &old {
            if !new.iter().any(|next| next.key == entry.key) {
                write(build.output.tablet, Mutation::delete_storage_key(&entry.key))?;
            }
        }
        for entry in &new {
            if !old.contains(entry) {
                write(
                    build.output.tablet,
                    Mutation::put(&entry.key, entry.value_or(key)),
                )?;
            }
        }
        Ok(())
    }
}
