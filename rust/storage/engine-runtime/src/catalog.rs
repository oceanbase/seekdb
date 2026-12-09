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

use tablet_storage::TabletStore;
use transaction::{
    CommitProgress, EffectKind, Isolation, Mutation, Snapshot, StorageEffect, TabletId,
};

use crate::{Error, Instance};

pub(crate) const TABLET: TabletId = TabletId(1);

pub struct Table {
    pub tablet: TabletId,
    pub definition: Vec<u8>,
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
        row.map(|row| {
            let (id, definition) = row.value.split_at_checked(8).ok_or(Error::InvalidCatalog)?;
            Ok(Table {
                tablet: decode_tablet(id)?,
                definition: definition.to_vec(),
            })
        })
        .transpose()
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table(&self, name: &str, definition: &[u8]) -> Result<TabletId, Error> {
        self.change_table(name, Some(definition))
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table(&self, name: &str) -> Result<TabletId, Error> {
        self.change_table(name, None)
    }

    fn change_table(&self, name: &str, definition: Option<&[u8]>) -> Result<TabletId, Error> {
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
            let (tablet, kind) = match (definition, &table) {
                (Some(_), Some(_)) => return Err(Error::TableExists),
                (None, None) => return Err(Error::TableNotFound),
                (Some(_), None) => (
                    TabletId(
                        tx.id()
                            .0
                            .checked_add(TABLET.0)
                            .ok_or(Error::InvalidCatalog)?,
                    ),
                    EffectKind::CreateNativeTablets,
                ),
                (None, Some(table)) => (table.tablet, EffectKind::DropTablets),
            };
            let id = tablet.0.to_le_bytes();
            let statement = self
                .engine
                .begin_statement(&tx)
                .map_err(Error::Transaction)?;
            let write = if let Some(definition) = definition {
                let mut value = id.to_vec();
                value.extend_from_slice(definition);
                self.tablets
                    .insert_batch(
                        &self.engine,
                        &tx,
                        &statement,
                        TABLET.into(),
                        &[Mutation::insert(name.as_bytes(), &value)],
                    )
                    .map_err(Error::Tablet)
            } else {
                let previous = table.as_ref().ok_or(Error::InvalidCatalog)?;
                let mut value = id.to_vec();
                value.extend_from_slice(&previous.definition);
                let key = name.as_bytes();
                self.engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        TABLET,
                        &[Mutation::delete_row(key, Some(key), &value)],
                    )
                    .map_err(Error::Transaction)
            };
            let end = self.engine.end_statement(&tx, &statement, write.is_err());
            write?;
            end.map_err(Error::Transaction)?;
            if kind == EffectKind::DropTablets {
                self.engine.stage_tablet_removal(&tx, &[tablet])
            } else {
                self.engine
                    .stage_storage_effect(&tx, StorageEffect { kind, payload: &id })
            }
            .map_err(Error::Transaction)?;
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
                &[Mutation::insert(b"pending", &id)],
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
