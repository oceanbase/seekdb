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

//! MVCC checks for catalog-owned write-only indexes. Only expression
//! validation needs transient state, never the set of index write targets.

use crate::{Mutation, Statement, StorageEngine, TabletError, TabletId, Transaction, TransactionError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use storage_row::Dml;

#[derive(Default)]
pub(crate) struct Validation {
    failed: Mutex<BTreeMap<TabletId, BTreeSet<transaction::TxId>>>,
}

struct ExpressionCheck<'a> {
    validation: &'a Validation,
    index: TabletId,
}

impl Drop for ExpressionCheck<'_> {
    fn drop(&mut self) {
        self.validation.failed.lock().unwrap().remove(&self.index);
    }
}

impl StorageEngine {
    pub(crate) fn defer_projection_error(
        &self, tx: &Transaction, index: TabletId,
    ) -> error::Result<bool> {
        let mut checks = self.validation.failed.lock().unwrap();
        if let Some(writers) = checks.get_mut(&index) {
            writers.insert(tx.0.id());
            return Ok(true);
        }
        // Before the final run, the builder's writer wait and subsequent
        // scan cover this transaction. Once sealed, reject a late failure
        // even if the writer still has a write-only descriptor.
        Ok(!self.tablets.baseline_complete(index)?)
    }

    pub(crate) fn validate_index(
        &self, tx: &Transaction, source: TabletId, index: TabletId,
        online: catalog_storage::OnlineIndex, unique: bool,
        finish: impl FnOnce() -> error::Result<()>,
        mut validate: impl FnMut() -> error::Result<()>,
    ) -> error::Result<()> {
        let check = online.validate_expression.then(|| {
            self.validation.failed.lock().unwrap().insert(index, BTreeSet::new());
            ExpressionCheck { validation: &self.validation, index }
        });
        finish()?;
        if !unique && check.is_none() {
            return Ok(());
        }
        // Writers that saw only part of the baseline must decide. Later
        // writers arbitrate against all keys and need not stop publication.
        self.engine.wait_for_index_writers(&tx.0, source, online.lock.id)
            .map_err(TransactionError::classify)?;
        let Some(_check) = check else { return validate() };
        loop {
            let failed = std::mem::take(self.validation.failed.lock().unwrap().get_mut(&index).unwrap());
            self.engine.wait_for_failed_projections(&tx.0, failed)
                .map_err(TransactionError::classify)?;
            validate()?;
            let mut checks = self.validation.failed.lock().unwrap();
            if checks[&index].is_empty() {
                checks.remove(&index);
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn write_projection(
        &self, tx: &Transaction, statement: &Statement, tablet: TabletId,
        unique: bool, mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        let key = mutation.key();
        let change = match mutation.full_value() {
            Some(value) => Mutation::put(key, value),
            None => Mutation::delete_storage_key(key),
        };
        let apply = |base: Option<transaction::InsertBase<'_>>| {
            self.engine.write_index_projection(&tx.0, &statement.0, tablet, change, base)
        };
        if unique && mutation.is_insert() {
            // Even an older repeatable-read writer checks the current key.
            let snapshot = self.engine.catalog_snapshot(&tx.0).map_err(TabletError::transaction)?;
            return self.tablets.with_insert_base(&snapshot, tablet, &[change], |base| apply(Some(base)))?
                .map_err(TabletError::transaction);
        }
        if let (true, Some(Dml::Delete { before } | Dml::Update { before })) = (unique, mutation.dml()) {
            // Another primary can already own a key missing from the
            // baseline. A historical delete must not erase its projection.
            let snapshot = self.engine.catalog_snapshot(&tx.0).map_err(TabletError::transaction)?;
            let read = self.tablets.pin_read(tablet, &snapshot)?;
            if read.get_many(&[key])?.pop().flatten().is_some_and(|row| row.value.as_ref() != before) {
                return Ok(());
            }
        }
        apply(None).map_err(TabletError::transaction)
    }
}
