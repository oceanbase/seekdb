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

use std::num::NonZeroU64;
use std::ops::Bound::Unbounded;
use std::sync::TryLockError;
use std::time::Duration;

use transaction::{Isolation, Mutation, ScanRange, Snapshot, TabletId, Transaction};

use super::TableName;
use crate::{Error, Instance};

impl Instance {
    /// Fork the published table and its indexes at one committed snapshot.
    /// The destination roots and copied rows appear with the catalog row.
    pub fn fork_table<E: From<Error>>(
        &self,
        source: TableName<'_>,
        destination: TableName<'_>,
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let destination_key = destination.key()?;
        let _guard = loop {
            check()?;
            match self.ddl.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(_)) => return Err(Error::InvalidCatalog.into()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let source = self
            .find_table(&snapshot, source)?
            .ok_or(Error::TableNotFound)?;
        if self.table_record(&snapshot, destination)?.is_some()
            || self.find_view(&snapshot, destination)?.is_some()
        {
            return Err(Error::TableExists.into());
        }

        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let roots = self
                .stage_create_tablets(&tx, source.partition_count() - 1 + source.indexes.len())?;
            for (from, to) in source.tablets().zip(roots.iter().copied()) {
                self.populate_tablet(&tx, &snapshot, from, to, &mut check, |key, value, write| {
                    write(Mutation::put(key, value))
                })?;
            }
            check()?;
            let table = source.relocate(roots, NonZeroU64::MIN);
            self.change_catalog_record(&tx, &destination_key, None, Some(&table.encode()))?;
            check()
        })();
        self.finish_catalog(&tx, staged)
    }

    pub(super) fn populate_tablet<E: From<Error>>(
        &self,
        tx: &Transaction,
        snapshot: &Snapshot,
        source: TabletId,
        target: TabletId,
        check: &mut impl FnMut() -> Result<(), E>,
        mut project: impl FnMut(&[u8], &[u8], &mut super::IndexBuildWrite<'_, E>) -> Result<(), E>,
    ) -> Result<(), E> {
        check()?;
        let read = self
            .tablets
            .pin_read(source, snapshot)
            .map_err(Error::Tablet)?;
        let rows = read
            .scan(ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;

        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let copy: Result<(), E> = (|| {
            let mut write = |mutation: Mutation<'_>| {
                self.engine
                    .write_statement_batch(tx, &statement, target, &[mutation])
                    .map_err(|error| Error::Transaction(error).into())
            };
            for row in rows {
                check()?;
                let (key, row) = row.map_err(Error::Tablet)?;
                project(&key, &row.value, &mut write)?;
            }
            Ok(())
        })();
        let end = self.engine.end_statement(tx, &statement, copy.is_err());
        copy?;
        end.map_err(|error| Error::Transaction(error).into())
    }
}
