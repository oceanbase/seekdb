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

use std::num::NonZeroU64;

use tablet_storage::TabletStore;
use transaction::{
    CommitProgress, EffectKind, Isolation, Mutation, Snapshot, StorageEffect, TabletId,
};

use crate::{Error, Instance};

pub(crate) const TABLET: TabletId = TabletId(1);
const TABLE_FORMAT: &[u8; 4] = b"STBL";

pub struct Table {
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    pub definition: Vec<u8>,
}

enum Change<'a> {
    Create(&'a [u8]),
    Drop,
    Revise {
        expected: NonZeroU64,
        definition: &'a [u8],
    },
}

impl Table {
    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 16 + self.definition.len());
        value.extend_from_slice(TABLE_FORMAT);
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&self.definition);
        value
    }

    fn decode(value: &[u8]) -> Result<Self, Error> {
        let value = value
            .strip_prefix(TABLE_FORMAT)
            .ok_or(Error::InvalidCatalog)?;
        let (id, rest) = value
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidCatalog)?;
        let (revision, definition) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        Ok(Self {
            tablet: decode_tablet(id)?,
            revision: NonZeroU64::new(u64::from_le_bytes(*revision))
                .ok_or(Error::InvalidCatalog)?,
            definition: definition.to_vec(),
        })
    }

    pub fn write_target(&self) -> transaction::WriteTarget {
        transaction::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

impl Instance {
    pub fn find_table(&self, snapshot: &Snapshot, name: &str) -> Result<Option<Table>, Error> {
        let read = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        let [row] = read
            .get_many(&[name.as_bytes()])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        row.map(|row| Table::decode(&row.value)).transpose()
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table(&self, name: &str, definition: &[u8]) -> Result<TabletId, Error> {
        self.change_table(name, Change::Create(definition))
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table(&self, name: &str) -> Result<TabletId, Error> {
        self.change_table(name, Change::Drop)
    }

    /// Publish metadata for the same physical layout. The expected revision
    /// protects a caller that prepared the new metadata before acquiring DDL admission.
    pub fn revise_table(
        &self,
        name: &str,
        expected: NonZeroU64,
        definition: &[u8],
    ) -> Result<(), Error> {
        self.change_table(
            name,
            Change::Revise {
                expected,
                definition,
            },
        )
        .map(|_| ())
    }

    fn change_table(&self, name: &str, change: Change<'_>) -> Result<TabletId, Error> {
        if name.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let table = self.find_table(&snapshot, name)?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let key = name.as_bytes();
            let (next, tablet) = match (change, table.as_ref()) {
                (Change::Create(_), Some(_)) => return Err(Error::TableExists),
                (Change::Drop | Change::Revise { .. }, None) => return Err(Error::TableNotFound),
                (Change::Create(definition), None) => {
                    let tablet = TabletId(
                        tx.id()
                            .0
                            .checked_add(TABLET.0)
                            .ok_or(Error::InvalidCatalog)?,
                    );
                    let id = tablet.0.to_le_bytes();
                    self.engine
                        .stage_storage_effect(
                            &tx,
                            StorageEffect {
                                kind: EffectKind::CreateNativeTablets,
                                payload: &id,
                            },
                        )
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
                            tablet,
                            revision: NonZeroU64::MIN,
                            definition: definition.to_vec(),
                        }),
                        tablet,
                    )
                }
                (Change::Drop, Some(table)) => {
                    self.engine
                        .stage_tablet_removal(&tx, &[table.tablet])
                        .map_err(Error::Transaction)?;
                    (None, table.tablet)
                }
                (
                    Change::Revise {
                        expected,
                        definition,
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    let revision = table.revision.checked_add(1).ok_or(Error::InvalidCatalog)?;
                    self.engine
                        .stage_write_schema(&tx, &[table.tablet], revision)
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
                            tablet: table.tablet,
                            revision,
                            definition: definition.to_vec(),
                        }),
                        table.tablet,
                    )
                }
            };
            let statement = self
                .engine
                .begin_statement(&tx)
                .map_err(Error::Transaction)?;
            let write = match (&next, &table) {
                (Some(next), None) => self
                    .tablets
                    .insert_batch(
                        &self.engine,
                        &tx,
                        &statement,
                        TABLET.into(),
                        &[Mutation::insert(key, &next.encode())],
                    )
                    .map_err(Error::Tablet),
                (Some(next), Some(previous)) => self
                    .engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        TABLET,
                        &[Mutation::update(key, &next.encode(), &previous.encode())],
                    )
                    .map_err(Error::Transaction),
                (None, Some(previous)) => self
                    .engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        TABLET,
                        &[Mutation::delete_row(key, Some(key), &previous.encode())],
                    )
                    .map_err(Error::Transaction),
                (None, None) => Err(Error::InvalidCatalog),
            };
            let end = self.engine.end_statement(&tx, &statement, write.is_err());
            write?;
            end.map_err(Error::Transaction)?;
            Ok(tablet)
        })();
        let tablet = match staged {
            Ok(tablet) => tablet,
            Err(error) => {
                self.engine.abort(&tx).map_err(Error::Transaction)?;
                return Err(error);
            }
        };
        if let CommitProgress::Install(commit) = self
            .engine
            .commit_with_storage(&tx)
            .map_err(Error::Transaction)?
        {
            install(&self.tablets, commit.effects())
                .map_err(|error| Error::CommitUnknown(Box::new(error)))?;
            commit
                .publish()
                .map_err(|error| Error::CommitUnknown(Box::new(Error::Transaction(error))))?;
        }
        Ok(tablet)
    }
}

fn decode_tablet(payload: &[u8]) -> Result<TabletId, Error> {
    let id = u64::from_le_bytes(payload.try_into().map_err(|_| Error::InvalidCatalog)?);
    if id <= TABLET.0 {
        return Err(Error::InvalidCatalog);
    }
    Ok(TabletId(id))
}

pub(crate) fn install<T: AsRef<[u8]>>(
    tablets: &TabletStore,
    effects: &[StorageEffect<T>],
) -> Result<(), Error> {
    for effect in effects {
        match effect.kind {
            EffectKind::CreateNativeTablets => tablets
                .register(decode_tablet(effect.payload.as_ref())?)
                .map_err(Error::Tablet)?,
            // The transaction engine publishes retirement at the commit version.
            EffectKind::DropTablets => {
                decode_tablet(effect.payload.as_ref())?;
            }
            EffectKind::WriteSchema => {}
            _ => return Err(Error::InvalidCatalog),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use transaction::Transaction;

    #[test]
    fn restart_installs_root_before_publishing_catalog_row() {
        let dir = tempfile::tempdir().unwrap();
        let tablet;
        {
            let instance = Instance::open(dir.path()).unwrap();
            let tx = instance
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            tablet = TabletId(tx.id().0 + TABLET.0);
            persist_without_installing(&instance, &tx, tablet);
            assert!(matches!(
                instance.tablets.pin(tablet),
                Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
            ));
        }
        let instance = Instance::open(dir.path()).unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        assert_eq!(
            instance
                .find_table(&snapshot, "pending")
                .unwrap()
                .unwrap()
                .tablet,
            tablet
        );
        assert!(instance.tablets.pin(tablet).is_ok());
    }

    fn persist_without_installing(instance: &Instance, tx: &Transaction, tablet: TabletId) {
        let id = tablet.0.to_le_bytes();
        let statement = instance.engine.begin_statement(tx).unwrap();
        instance
            .tablets
            .insert_batch(
                &instance.engine,
                tx,
                &statement,
                TABLET.into(),
                &[Mutation::insert(
                    b"pending",
                    &Table {
                        tablet,
                        revision: NonZeroU64::MIN,
                        definition: vec![],
                    }
                    .encode(),
                )],
            )
            .unwrap();
        instance
            .engine
            .end_statement(tx, &statement, false)
            .unwrap();
        instance
            .engine
            .stage_storage_effect(
                tx,
                StorageEffect {
                    kind: EffectKind::CreateNativeTablets,
                    payload: &id,
                },
            )
            .unwrap();
        let CommitProgress::Install(receipt) = instance.engine.commit_with_storage(tx).unwrap()
        else {
            panic!("create must wait for tablet installation");
        };
        drop(receipt);
    }
}
