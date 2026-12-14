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

use std::{num::NonZeroU64, sync::MutexGuard};

use tablet_storage::TabletStore;
use transaction::{
    CommitProgress, EffectCommitError, EffectKind, StorageEffect, TabletId, Transaction,
};

use crate::{Error, StorageEngine};

/// Fixed root for application metadata, provisioned before WAL recovery.
pub const METADATA_TABLET: TabletId = TabletId(1);

impl StorageEngine {
    /// Serialize tablet topology changes with capture of a physical baseline.
    pub fn lock_tablet_lifecycle(&self) -> Result<MutexGuard<'_, ()>, Error> {
        self.tablet_lifecycle
            .lock()
            .map_err(|_| Error::Io(std::io::Error::other("tablet lifecycle lock poisoned")))
    }

    pub fn stage_create_tablet(&self, tx: &Transaction) -> Result<TabletId, Error> {
        Ok(self.stage_create_tablets(tx, 0)?[0])
    }

    pub fn stage_create_tablets(
        &self,
        tx: &Transaction,
        additional: usize,
    ) -> Result<Vec<TabletId>, Error> {
        let tablet_id = |id: u64| {
            id.checked_add(METADATA_TABLET.0)
                .map(TabletId)
                .ok_or(Error::InvalidTabletEffect)
        };
        let mut tablets = vec![tablet_id(tx.id().0)?];
        for _ in 0..additional {
            let id = self
                .engine
                .allocate_object_id()
                .map_err(Error::Transaction)?;
            tablets.push(tablet_id(id.get())?);
        }
        self.engine
            .stage_tablet_creation(tx, &tablets)
            .map_err(Error::Transaction)?;
        Ok(tablets)
    }

    /// Reserve the tablets against writes and retire them at the commit version.
    pub fn stage_retire_tablets(
        &self,
        tx: &Transaction,
        tablets: &[TabletId],
    ) -> Result<(), Error> {
        if tablets.is_empty() {
            return Ok(());
        }
        self.engine
            .stage_tablet_removal(tx, tablets)
            .map_err(Error::Transaction)
    }

    /// Reserve a tablet against writers and fence older write revisions at commit.
    pub fn stage_tablet_write_revision(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        revision: NonZeroU64,
    ) -> Result<(), Error> {
        self.engine
            .stage_write_schema(tx, &[tablet], revision)
            .map_err(Error::Transaction)
    }

    /// Commit a transaction and install its durable storage effects before visibility.
    pub fn commit(&self, tx: &Transaction) -> Result<(), Error> {
        if let CommitProgress::Install(commit) = self
            .engine
            .commit_with_storage(tx)
            .map_err(Error::Transaction)?
        {
            commit
                .install(|commit| install_effects(
                    &self.tablets, commit.effects(), commit.version(), commit.lsn(),
                    |tablet, lower, through| commit.stream_source_rows(tablet, lower, through),
                ))
                .map_err(|error| {
                    let cause = match error {
                        EffectCommitError::Install(error) => error,
                        EffectCommitError::Transaction(error) => Error::Transaction(error),
                    };
                    Error::CommitUnknown(Box::new(cause))
                })?;
        }
        Ok(())
    }
}

pub(crate) fn install_effects<T: AsRef<[u8]>>(
    tablets: &TabletStore,
    effects: &[StorageEffect<T>],
    version: u64,
    lsn: u64,
    mut source_rows: impl FnMut(TabletId, u64, u64) -> transaction::Result<transaction::CommittedRows>,
) -> Result<(), Error> {
    for effect in effects {
        match effect.kind {
            EffectKind::CreateTablets => {
                let ids = effect
                    .created_tablets()
                    .ok_or(Error::InvalidTabletEffect)?
                    .collect::<Vec<_>>();
                if ids.iter().any(|id| id.0 <= METADATA_TABLET.0) {
                    return Err(Error::InvalidTabletEffect);
                }
                tablets.register_batch(&ids).map_err(Error::Tablet)?;
            }
            // The transaction engine publishes retirement at the commit version.
            EffectKind::DropTablets => {
                let ids = effect.removed_tablets().ok_or(Error::InvalidTabletEffect)?;
                if ids.into_iter().any(|id| id.0 <= METADATA_TABLET.0) {
                    return Err(Error::InvalidTabletEffect);
                }
            }
            EffectKind::External(_) => tablets
                .install_tablet_effect(effect, version, lsn, &mut source_rows)
                .map_err(Error::Tablet)?,
            EffectKind::WriteSchema | EffectKind::DdlSignal | EffectKind::SnapshotRetention
                | EffectKind::WriteReservation | EffectKind::ObjectLocks => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use transaction::{Isolation, Mutation};

    #[test]
    fn recovery_rejects_a_missing_empty_tablet_without_a_catalog_entry() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageEngine::open(dir.path()).unwrap();
        let tablet = storage.allocate_test_tablet();
        let checkpoint = storage.transaction_engine().checkpoint().unwrap();
        assert!(checkpoint.required_publications().is_empty());
        assert_eq!(checkpoint.live_tablets(), &[tablet]);
        storage.checkpoint().unwrap();
        storage
            .tablets
            .remove_retired_tablet(tablet, std::num::NonZeroUsize::MIN)
            .unwrap();
        drop(storage);

        assert!(matches!(
            StorageEngine::open_existing(dir.path()),
            Err(Error::Tablet(tablet_storage::Error::UnregisteredTablet(id))) if id == tablet
        ));
    }

    #[test]
    fn replay_applies_tablet_retirement_after_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageEngine::open(dir.path()).unwrap();
        let tablet = storage.allocate_test_tablet();
        storage.checkpoint().unwrap();
        storage.retire_test_tablet(tablet);
        drop(storage);

        let reopened = StorageEngine::open_existing(dir.path()).unwrap();
        assert!(reopened
            .transaction_engine()
            .checkpoint()
            .unwrap()
            .live_tablets()
            .is_empty());
    }

    #[test]
    fn root_installation_rejects_the_whole_group_when_a_tablet_is_retired() {
        let dir = tempfile::tempdir().unwrap();
        let instance = StorageEngine::open(dir.path()).unwrap();
        let retired = instance.allocate_test_tablet();
        let first = TabletId(retired.0 + 64);
        let engine = instance.transaction_engine();
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        engine
            .write_statement_batch(
                &writer,
                &statement,
                retired,
                &[Mutation::put(b"a", b"one"), Mutation::put(b"b", b"two")],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        engine.commit(&writer).unwrap();
        instance.tablets.flush(engine, retired).unwrap().unwrap();
        instance.retire_test_tablet(retired);
        instance.checkpoint().unwrap();
        assert!(!engine.can_release_tablet(retired).unwrap());
        drop(statement);
        engine.advance_history_floor(engine.snapshot(None).unwrap().version()).unwrap();
        instance.checkpoint().unwrap();
        assert!(engine.can_release_tablet(retired).unwrap());
        assert!(!instance
            .tablets
            .remove_retired_tablet(retired, std::num::NonZeroUsize::MIN)
            .unwrap());

        let payload = [first, retired]
            .into_iter()
            .flat_map(|id| id.0.to_le_bytes())
            .collect::<Vec<_>>();
        let effects = [StorageEffect {
            kind: EffectKind::CreateTablets,
            payload,
        }];
        assert!(matches!(
            install_effects(&instance.tablets, &effects, 1, 0, |_, _, _| unreachable!()),
            Err(Error::Tablet(tablet_storage::Error::StaleRoot))
        ));

        drop(instance);
        let instance = StorageEngine::open_existing(dir.path()).unwrap();
        assert!(matches!(
            instance.tablets.pin(first),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == first
        ));
    }

    #[test]
    fn restart_installs_only_the_durable_backfill_attempt() {
        use tablet_storage::BackfillAttempt;
        use transaction::{SnapshotId, SnapshotPoint};

        let dir = tempfile::tempdir().unwrap();
        let attempt = {
            let storage = StorageEngine::open(dir.path()).unwrap();
            let engine = storage.transaction_engine();
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let tablet = storage.stage_create_tablet(&tx).unwrap();
            storage.tablets.register_pending_backfill(tablet).unwrap();
            storage.commit(&tx).unwrap();
            let source = SnapshotId(NonZeroU64::MIN);
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            engine.stage_hold_snapshot(&tx, source, SnapshotPoint::Commit).unwrap();
            storage.commit(&tx).unwrap();
            let base = engine.open_held_snapshot(source).unwrap().unwrap().version();
            let attempt = BackfillAttempt {
                tablet, source, base_version: NonZeroU64::new(base).unwrap(), attempt: NonZeroU64::MIN,
            };
            for rollback in [true, false] {
                let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                // An aborted newer attempt would mask the committed older one if replay installed it.
                let mut staged = attempt;
                if rollback { staged.attempt = NonZeroU64::new(2).unwrap(); }
                let effect = staged.begin_effect();
                engine.stage_storage_effect(&tx, StorageEffect { kind: effect.kind, payload: &effect.payload }).unwrap();
                if rollback {
                    engine.abort(&tx).unwrap();
                } else {
                    let CommitProgress::Install(receipt) = storage.engine.commit_with_storage(&tx).unwrap()
                        else { panic!("backfill requires physical installation") };
                    drop(receipt);
                }
            }
            assert!(storage.tablets.pin(tablet).unwrap().restore_point().attempt.is_none());
            attempt
        };
        for _ in 0..2 {
            let storage = StorageEngine::open_existing(dir.path()).unwrap();
            assert_eq!(storage.tablets.pin(attempt.tablet).unwrap().restore_point().attempt, Some(attempt));
        }
    }

    #[test]
    fn restart_installs_roots_before_publishing_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let roots;
        {
            let storage = StorageEngine::open(dir.path()).unwrap();
            let tx = storage
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            roots = storage.stage_create_tablets(&tx, 1).unwrap();
            let statement = storage.engine.begin_statement(&tx).unwrap();
            storage
                .tablets
                .insert_batch(
                    &storage.engine,
                    &tx,
                    &statement,
                    METADATA_TABLET.into(),
                    &[Mutation::insert(b"pending", b"two new roots")],
                )
                .unwrap();
            storage
                .engine
                .end_statement(&tx, &statement, false)
                .unwrap();
            let CommitProgress::Install(receipt) = storage.engine.commit_with_storage(&tx).unwrap()
            else {
                panic!("create must wait for tablet installation");
            };
            let failed = receipt.install(|_| {
                storage.tablets.register(roots[0]).map_err(Error::Tablet)?;
                Err(Error::InvalidTabletEffect)
            });
            assert!(matches!(
                failed,
                Err(EffectCommitError::Install(Error::InvalidTabletEffect))
            ));
            assert!(matches!(
                storage.tablets.pin(roots[1]),
                Err(tablet_storage::Error::UnregisteredTablet(id)) if id == roots[1]
            ));
        }
        let storage = StorageEngine::open_existing(dir.path()).unwrap();
        assert!(roots
            .into_iter()
            .all(|tablet| storage.tablets.pin(tablet).is_ok()));
        let snapshot = storage.engine.snapshot(None).unwrap();
        let metadata = storage
            .tablets
            .pin_read(METADATA_TABLET, &snapshot)
            .unwrap();
        let row = metadata
            .get_many(&[b"pending"])
            .unwrap()
            .pop()
            .flatten()
            .unwrap();
        assert_eq!(row.value.as_ref(), b"two new roots");
    }
}
