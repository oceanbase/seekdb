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
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, RwLock};
use storage_row::{Dml, RowData};

#[derive(Default)]
pub(crate) struct Builds {
    tables: RwLock<BTreeMap<TabletId, Arc<Build>>>,
}

struct Build {
    online: OnlineIndex,
    output: Arc<crate::tablet::index::PrivateIndex>,
    revision: NonZeroU64,
    // A failed projection is not a failure of the business statement.
    // Only its transaction decision tells us whether it needs validation.
    failed: Mutex<Option<BTreeSet<transaction::TxId>>>,
}

pub(crate) struct Registration<'a> {
    builds: &'a Builds,
    source: TabletId,
    build: Arc<Build>,
}

impl Registration<'_> {
    pub(crate) fn publish(
        &self,
        storage: &StorageEngine,
        tx: &Transaction,
        mut validate: impl FnMut() -> error::Result<()>,
    ) -> error::Result<()> {
        let build = &self.build;
        if build.online.unique_name.is_some() || build.online.validate_expression {
            // The last baseline run is installed. Later writers probe the
            // complete index and may stay active through publication.
            storage.engine.wait_for_index_writers(&tx.0, self.source, build.online.lock.id)
                .map_err(TransactionError::classify)?;
            loop {
                let failed = std::mem::take(self.build.failed.lock().unwrap().as_mut().unwrap());
                storage.engine.wait_for_failed_projections(&tx.0, failed)
                    .map_err(TransactionError::classify)?;
                validate()?;
                let mut failed = build.failed.lock().unwrap();
                if failed.as_ref().unwrap().is_empty() {
                    // An in-flight expression failure after this point must
                    // retry against the published catalog, never slip through.
                    *failed = None;
                    break;
                }
            }
        }
        storage.engine.reserve_index_publication(&tx.0, self.source, build.revision)
            .map_err(TransactionError::classify)?;
        crate::catalog_step("revision");
        Ok(())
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
        let output = tx.1.private_index(index).ok_or(crate::Error::InvalidTabletEffect)?;
        let relation = online.lock.id;
        let build = Arc::new(Build {
            online,
            output,
            revision,
            failed: Mutex::new(Some(BTreeSet::new())),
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
        let tablet = build.output.tablet;
        let project = |row| match (build.online.project)(key, row) {
            Ok(entries) => Ok(entries),
            Err(_) if build.online.validate_expression => {
                let mut failed = build.failed.lock().unwrap();
                let Some(writers) = failed.as_mut() else {
                    return Err(TabletError::transaction(error::transaction::Failure::Conflict.into()));
                };
                writers.insert(tx.0.id());
                Ok(storage_row::IndexRows::new())
            }
            Err(_) => Err(TabletError::InvalidExport),
        };
        let old = before.map(project).transpose()?.unwrap_or_default();
        let new = after.map(project).transpose()?.unwrap_or_default();
        let unique = build.online.unique_name.as_ref();
        let write = |change: Mutation<'_>, check: bool| -> Result<(), TabletError> {
            let apply = |base: Option<transaction::InsertBase<'_>>| {
                self.engine.write_index_projection(&tx.0, &statement.0, tablet, change, base)
            };
            let result = if check {
                // A repeatable-read writer may have a snapshot older than
                // the baseline. Uniqueness always uses the current key.
                let snapshot = self.engine.catalog_snapshot(&tx.0).map_err(TabletError::transaction)?;
                self.tablets.with_insert_base(&snapshot, tablet, &[change], |base| apply(Some(base)))?
            } else {
                apply(None)
            };
            result.map_err(|error| match error {
                transaction::Error::Outcome(error::transaction::Failure::DuplicateKey { .. }) => {
                    TabletError::DuplicateIndexKey(unique.unwrap().clone())
                }
                transaction::Error::Outcome(error::transaction::Failure::Conflict) => {
                    TabletError::IndexWriteConflict { tablet, key: change.key().to_vec() }
                }
                error => TabletError::transaction(error),
            })
        };
        for entry in &old {
            if new.iter().any(|next| next.key == entry.key) {
                continue;
            }
            if unique.is_some() {
                // Before the baseline is complete, a different primary may
                // already own this key. Do not erase its projection on a swap.
                let snapshot = self.engine.catalog_snapshot(&tx.0).map_err(TabletError::transaction)?;
                let read = self.tablets.pin_read(tablet, &snapshot)?;
                if read.get_many(&[&entry.key])?.pop().flatten()
                    .is_some_and(|row| row.value.as_ref() != entry.value_or(key))
                {
                    continue;
                }
            }
            write(Mutation::delete_storage_key(&entry.key), false)?;
        }
        for entry in &new {
            if !old.contains(entry) {
                let insert = unique.is_some() && !old.iter().any(|prior| prior.key == entry.key);
                write(Mutation::put(&entry.key, entry.value_or(key)), insert)?;
            }
        }
        Ok(())
    }
}
