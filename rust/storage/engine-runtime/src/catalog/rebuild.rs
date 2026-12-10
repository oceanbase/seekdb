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

use std::sync::TryLockError;
use std::time::Duration;

use transaction::{Isolation, Mutation, TabletId};

use super::{IndexBuildWrite, IndexKind, Table, TableName};
use crate::{Error, Instance};

impl Instance {
    /// Rebuild the table at a fixed source snapshot with writers excluded.
    /// Old snapshots keep the previous roots and see no intermediate schema.
    pub fn rebuild_table<E: From<Error>>(
        &self,
        name: TableName<'_>,
        expected: &Table,
        index_metadata_keys: &[&[u8]],
        mut check: impl FnMut() -> Result<(), E>,
        mut project: impl FnMut(TabletId, &[u8], &[u8], &mut IndexBuildWrite<'_, E>) -> Result<(), E>,
    ) -> Result<(), E> {
        let key = name.key()?;
        let old_roots = expected.tablets().collect::<Vec<_>>();
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let reserved = (|| {
            loop {
                check()?;
                match self.ddl.try_lock() {
                    Ok(guard) => {
                        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
                        let before = self
                            .table_record(&snapshot, name)?
                            .ok_or(Error::TableNotFound)?;
                        let table = Table::decode(&before)?;
                        drop(snapshot);
                        if table.tablet != expected.tablet || table.revision != expected.revision {
                            return Err(Error::Transaction(transaction::Error::StaleSchema).into());
                        }
                        if table.building.is_some() {
                            return Err(Error::Transaction(transaction::Error::Conflict).into());
                        }

                        match self.engine.reserve_tablet_writes(&tx, &old_roots) {
                            Ok(()) => return Ok((guard, before, table)),
                            Err(transaction::Error::Conflict) => {}
                            Err(error) => return Err(Error::Transaction(error).into()),
                        }
                    }
                    Err(TryLockError::Poisoned(_)) => return Err(Error::InvalidCatalog.into()),
                    Err(TryLockError::WouldBlock) => {}
                }
                // Let unrelated DDL run while waiting for a writer on these roots.
                std::thread::sleep(Duration::from_millis(2));
            }
        })();
        let (_guard, before, table) = match reserved {
            Ok(reserved) => reserved,
            Err(error) => return self.finish_catalog(&tx, Err(error)),
        };
        let staged = (|| {
            let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
            let roots = self.stage_create_tablets(&tx, old_roots.len() - 1)?;
            let target = table.relocate(roots, table.next_revision()?);
            let sources = table.base_tablets().collect::<Vec<_>>();
            for (from, to) in sources.iter().copied().zip(target.base_tablets()) {
                self.populate_tablet(&tx, &snapshot, from, to, &mut check, |key, value, write| {
                    write(Mutation::put(key, value))
                })?;
            }
            for (old, new) in table.indexes.iter().zip(&target.indexes) {
                if !matches!(old.kind, IndexKind::Fulltext { .. }) {
                    self.populate_tablet(
                        &tx,
                        &snapshot,
                        old.tablet,
                        new.tablet,
                        &mut check,
                        |key, value, write| write(Mutation::put(key, value)),
                    )?;
                    continue;
                }

                for &source in &sources {
                    self.populate_tablet(
                        &tx,
                        &snapshot,
                        source,
                        new.tablet,
                        &mut check,
                        |key, value, write| project(old.tablet, key, value, write),
                    )?;
                }
                let read = self
                    .tablets
                    .pin_read(old.tablet, &snapshot)
                    .map_err(Error::Tablet)?;
                let metadata = read.get_many(index_metadata_keys).map_err(Error::Tablet)?;
                let mutations = index_metadata_keys
                    .iter()
                    .zip(&metadata)
                    .filter_map(|(key, row)| row.as_ref().map(|row| Mutation::put(key, &row.value)))
                    .collect::<Vec<_>>();
                if !mutations.is_empty() {
                    let statement = self
                        .engine
                        .begin_statement(&tx)
                        .map_err(Error::Transaction)?;
                    let write = self
                        .engine
                        .write_statement_batch(&tx, &statement, new.tablet, &mutations);
                    let end = self.engine.end_statement(&tx, &statement, write.is_err());
                    write.map_err(Error::Transaction)?;
                    end.map_err(Error::Transaction)?;
                }
            }
            check()?;
            self.engine
                .stage_tablet_removal(&tx, &old_roots)
                .map_err(Error::Transaction)?;
            self.change_catalog_record(&tx, &key, Some(&before), Some(&target.encode()))?;
            check()
        })();
        self.finish_catalog(&tx, staged)
    }
}
