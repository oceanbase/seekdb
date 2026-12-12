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

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use crate::{Error, StorageEngine};

const RETIRED_METADATA_BATCH: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
const TABLET_MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(1);

/// Progress through the applied WAL is local to one maintenance worker.
#[derive(Default)]
pub(super) struct Maintenance {
    observed_lsn: Option<u64>,
    history_after: Option<transaction::TabletId>,
    space_after: Option<transaction::TabletId>,
    retired_after: Option<transaction::TabletId>,
}

#[derive(Debug)]
pub struct MaintenanceReport {
    pub recycled_through: u64,
}

impl StorageEngine {
    /// Advance one pass of storage maintenance under the caller's retention policy.
    pub fn maintain(&self, history_floor: u64) -> Result<Option<MaintenanceReport>, Error> {
        self.maintenance
            .lock()
            .map_err(|_| std::io::Error::other("storage maintenance lock poisoned"))?
            .tick(self, history_floor)
    }
}

impl Maintenance {
    fn tick(
        &mut self,
        instance: &StorageEngine,
        history_floor: u64,
    ) -> Result<Option<MaintenanceReport>, Error> {
        let report = match self.maintain(instance, history_floor) {
            Err(
                Error::Wal(wal::Error::ApplyPending)
                | Error::Transaction(transaction::Error::CheckpointRowsPending)
                | Error::Transaction(transaction::Error::EffectsPending)
                | Error::Transaction(transaction::Error::Wal(wal::Error::ApplyPending))
                | Error::Tablet(tablet_storage::Error::CutoffPending)
                | Error::Tablet(tablet_storage::Error::DeadlineExpired)
                | Error::Tablet(tablet_storage::Error::Transaction(transaction::Error::Wal(
                    wal::Error::ApplyPending,
                ))),
            ) => Ok(None),
            result => result,
        }?;
        // Bound optional work between publications. Admit one oversized
        // tablet for progress. Never interrupt an atomic manifest replacement.
        let tablets = instance.tablets();
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut budget = 16u64 << 20;
        // A steady stream of oversized history merges must not starve
        // release of already retired extents.
        tablets.reclaim_space().map_err(Error::Tablet)?;
        let candidates = tablets
            .history_candidates(self.history_after, 64)
            .map_err(Error::Tablet)?;
        for (i, tablet) in candidates.into_iter().enumerate() {
            let bytes = tablets.history_bytes(tablet).map_err(Error::Tablet)?;
            if i > 0 && (bytes > budget || Instant::now() >= deadline) {
                break;
            }
            self.history_after = Some(tablet);
            tablets
                .try_compact_history(instance.transaction_engine(), tablet)
                .map_err(Error::Tablet)?;
            budget = budget.saturating_sub(bytes);
        }
        if Instant::now() < deadline && budget != 0 {
            tablets
                .maintain_space(
                    instance.transaction_engine().reader(),
                    &mut self.space_after,
                    4 << 20,
                    budget.min(4 << 20),
                    deadline,
                )
                .map_err(Error::Tablet)?;
        }
        Ok(report)
    }

    fn maintain(
        &mut self,
        instance: &StorageEngine,
        history_floor: u64,
    ) -> Result<Option<MaintenanceReport>, Error> {
        let engine = instance.transaction_engine();
        let tablets = instance.tablets();

        let eviction = engine.tablets_for_eviction();
        for tablet in &eviction {
            tablets
                .resume_resident_eviction(
                    engine,
                    *tablet,
                    Instant::now() + TABLET_MAINTENANCE_TIMEOUT,
                )
                .map_err(Error::Tablet)?;
        }
        let applied = engine.applied_wal_position(0).map_err(Error::Transaction)?;
        if self.observed_lsn == Some(applied.curr_lsn) {
            let report = if eviction.is_empty() && !engine.has_reclaimable_checkpoint_outcomes() {
                None
            } else {
                Some(MaintenanceReport {
                    recycled_through: instance.publish_checkpoint()?,
                })
            };
            self.reclaim_retired(instance)?;
            return Ok(report);
        }

        if history_floor != 0 {
            engine
                .advance_history_floor(history_floor)
                .map_err(Error::Transaction)?;
        }
        flush_applied_tablets(instance, Some(TABLET_MAINTENANCE_TIMEOUT))?;

        // Keep the position from the start of the pass. Writes admitted while
        // individual roots were published may still need a follow-up flush.
        let recycled_through = instance.publish_checkpoint()?;
        self.observed_lsn = Some(applied.curr_lsn);
        self.reclaim_retired(instance)?;
        Ok(Some(MaintenanceReport { recycled_through }))
    }

    fn reclaim_retired(&mut self, instance: &StorageEngine) -> Result<(), Error> {
        let engine = instance.transaction_engine();
        let retired = engine
            .next_retired_tablet(self.retired_after)
            .map_err(Error::Transaction)?;
        self.retired_after = retired.map(|(tablet, _)| tablet);
        let Some((tablet, retired_scn)) = retired else {
            return Ok(());
        };

        instance.checkpoint.reclaim_retired(
            engine,
            instance.tablets(),
            tablet,
            retired_scn,
            RETIRED_METADATA_BATCH,
        )
    }
}

pub(super) fn flush_applied_tablets(
    instance: &StorageEngine,
    per_tablet_budget: Option<Duration>,
) -> Result<(), Error> {
    let engine = instance.transaction_engine();
    let tablets = instance.tablets();
    for tablet in engine.tablets_for_publication().map_err(Error::Transaction)? {
        let flush = || {
            tablets
                .flush_for_checkpoint(engine, tablet, per_tablet_budget.map(|d| Instant::now() + d))
                .result
        };
        match flush() {
            Err(tablet_storage::Error::UnregisteredTablet(_)) => {
                // A backfill may own private rows before its create effect
                // installs the root. Never ignore missing committed coverage.
                let (_, mut committed) = engine
                    .freeze_committed_tablet(tablet, 0)
                    .map_err(Error::Transaction)?
                    .into_rows();
                if committed
                    .next()
                    .transpose()
                    .map_err(Error::Transaction)?
                    .is_some()
                {
                    flush().map_err(Error::Tablet)?;
                }
            }
            result => {
                result.map_err(Error::Tablet)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use transaction::{Isolation, Mutation};

    #[test]
    fn explicit_checkpoint_finishes_after_maintenance_runs_out_of_time() {
        let directory = tempfile::tempdir().unwrap();
        let instance = StorageEngine::open(directory.path()).unwrap();
        let tablet = instance.allocate_test_tablet();
        let engine = instance.transaction_engine();
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        engine.write_statement_batch(&writer, &statement, tablet, &[Mutation::put(b"k", b"v")]).unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        engine.commit(&writer).unwrap();
        assert!(matches!(
            flush_applied_tablets(&instance, Some(Duration::ZERO)),
            Err(Error::Tablet(tablet_storage::Error::DeadlineExpired))
        ));
        assert!(instance.tablets().pin(tablet).unwrap().coverage().is_none());
        instance.checkpoint().unwrap();
        assert!(instance.tablets().pin(tablet).unwrap().coverage().is_some());
        drop(instance);
        let reopened = StorageEngine::open_existing(directory.path()).unwrap();
        let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
        let read = reopened.tablets().pin_read(tablet, &snapshot).unwrap();
        assert_eq!(read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"v");
    }

    #[test]
    fn checkpoint_reopens_with_published_tablet_rows() {
        let directory = tempfile::tempdir().unwrap();
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let tablet = instance.allocate_test_tablet();
            let engine = instance.transaction_engine();
            let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let statement = engine.begin_statement(&writer).unwrap();
            engine
                .write_statement_batch(
                    &writer,
                    &statement,
                    tablet,
                    &[Mutation::put(b"key", b"value")],
                )
                .unwrap();
            engine.end_statement(&writer, &statement, false).unwrap();
            engine.commit(&writer).unwrap();
            drop(statement);
            instance
                .tablets()
                .flush_and_reclaim(engine, tablet, 0, Instant::now() + Duration::from_secs(10))
                .result
                .unwrap();
            assert!(
                engine
                    .checkpoint()
                    .unwrap()
                    .required_publications()
                    .iter()
                    .any(|publication| publication.tablet == tablet)
            );
            instance.checkpoint().unwrap();
            tablet
        };

        let reopened = StorageEngine::open_existing(directory.path()).unwrap();
        let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
        let reader = reopened.tablets().pin_read(tablet, &snapshot).unwrap();
        let rows = reader.get_many(&[b"key"]).unwrap();
        assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), b"value");
    }

    #[test]
    fn active_writer_reopens_after_incremental_checkpoints_on_two_tablets() {
        let directory = tempfile::tempdir().unwrap();
        let value = vec![0x42; 1024];
        let (left, right) = {
            let storage = StorageEngine::open(directory.path()).unwrap();
            let left = storage.allocate_test_tablet();
            let right = storage.allocate_test_tablet();
            let engine = storage.transaction_engine();
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            for (tablet, count) in [(left, 2048usize), (right, 2048usize)] {
                for first in (0..count).step_by(64) {
                    let statement = engine.begin_statement(&tx).unwrap();
                    let keys: Vec<_> = (first..first + 64).map(usize::to_be_bytes).collect();
                    let rows: Vec<_> = keys.iter().map(|key| Mutation::put(key, &value)).collect();
                    engine.write_statement_batch(&tx, &statement, tablet, &rows).unwrap();
                    engine.end_statement(&tx, &statement, false).unwrap();
                }
            }
            let old = engine.snapshot(None).unwrap();
            storage.maintain(0).unwrap().expect("maintenance must publish this checkpoint");
            let records = storage.tablets().recovery_records().unwrap().unwrap();
            assert!(records.entries.values().map(Vec::len).sum::<usize>() + records.head.len() < 64 * 1024);
            for _ in 0..3 {
                storage.checkpoint().unwrap();
                let repeated = storage.tablets().recovery_records().unwrap().unwrap();
                assert_eq!(records.entries, repeated.entries);
                assert_eq!(records.head, repeated.head);
            }
            for tablet in [left, right] {
                let reader = storage.tablets().pin_read(tablet, &old).unwrap();
                assert!(reader.get_many(&[&0usize.to_be_bytes()]).unwrap()[0].is_none());
            }
            engine.commit(&tx).unwrap();
            for tablet in [left, right] {
                let reader = storage.tablets().pin_read(tablet, &old).unwrap();
                assert!(reader.get_many(&[&0usize.to_be_bytes()]).unwrap()[0].is_none());
            }
            (left, right)
        };
        let storage = StorageEngine::open_existing(directory.path()).unwrap();
        let snapshot = storage.transaction_engine().snapshot(None).unwrap();
        for tablet in [left, right] {
            let reader = storage.tablets().pin_read(tablet, &snapshot).unwrap();
            for key in [0usize, 1023, 2047] {
                let rows = reader.get_many(&[&key.to_be_bytes()]).unwrap();
                assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), value.as_slice());
            }
        }
    }

    #[test]
    fn crash_during_cross_tablet_write_recovers_both_or_neither() {
        const ROOT: &str = "STORAGE_ENGINE_CRASH_TEST_DIRECTORY";
        const PHASE: &str = "STORAGE_ENGINE_CRASH_TEST_PHASE";
        if let Some(path) = std::env::var_os(ROOT) {
            let storage = StorageEngine::open(std::path::Path::new(&path)).unwrap();
            let left = storage.allocate_test_tablet();
            let right = storage.allocate_test_tablet();
            storage.checkpoint().unwrap();
            let txns = storage.transaction_engine();
            let tx = txns.begin(Isolation::ReadCommitted, false).unwrap();
            let payload = vec![7; 128 * 1024];
            for tablet in [left, right] {
                let statement = txns.begin_statement(&tx).unwrap();
                txns.write_statement_batch(&tx, &statement, tablet, &[Mutation::put(b"k", &payload)]).unwrap();
                txns.end_statement(&tx, &statement, false).unwrap();
            }
            storage.tablets().flush_and_reclaim(txns, left, 0, Instant::now() + Duration::from_secs(10)).result.unwrap();
            let phase = std::env::var(PHASE).unwrap();
            if phase == "left-only" {
                assert!(matches!(storage.publish_checkpoint(), Err(Error::Transaction(transaction::Error::CheckpointRowsPending))));
            } else {
                storage.checkpoint().unwrap();
                if phase.starts_with("commit") {
                    txns.commit(&tx).unwrap();
                    if phase == "commit-checkpoint" {
                        storage.checkpoint().unwrap();
                    }
                }
            }
            // Deliberately bypass the database, WAL and transaction destructors.
            std::process::exit(42);
        }
        for phase in ["left-only", "both-flushed", "commit-log", "commit-checkpoint"] {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "maintenance::tests::crash_during_cross_tablet_write_recovers_both_or_neither"])
                .env(ROOT, dir.path()).env(PHASE, phase).status().unwrap();
            assert_eq!(status.code(), Some(42), "failed to reach crash point {phase}");
            for pass in 0..2 {
                let storage = StorageEngine::open_existing(dir.path()).unwrap();
                let snapshot = storage.transaction_engine().snapshot(None).unwrap();
                let mut checked = 0;
                for tablet in storage.tablets().pin_all().unwrap() {
                    if tablet.id() == crate::METADATA_TABLET { continue; }
                    let view = storage.tablets().pin_read(tablet.id(), &snapshot).unwrap();
                    let rows = view.get_many(&[b"k"]).unwrap();
                    if phase.starts_with("commit") {
                        assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), vec![7; 128 * 1024]);
                    } else {
                        assert!(rows[0].is_none());
                    }
                    checked += 1;
                }
                assert_eq!(checked, 2);
                if pass == 0 {
                    drop(snapshot);
                    storage.checkpoint().unwrap();
                }
            }
        }
    }

    #[test]
    fn checkpoint_reopens_with_empty_registered_tablet() {
        let directory = tempfile::tempdir().unwrap();
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let tablet = instance.allocate_test_tablet();
            assert!(instance.transaction_engine().checkpoint().unwrap().required_publications().is_empty());
            instance.checkpoint().unwrap();
            tablet
        };

        let reopened = StorageEngine::open_existing(directory.path()).unwrap();
        let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
        assert!(reopened.tablets().pin_read(tablet, &snapshot).is_ok());
        let engine = reopened.transaction_engine();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &statement, tablet, &[Mutation::put(b"key", b"new")])
            .unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap();
        drop(statement);
        let snapshot = engine.snapshot(None).unwrap();
        let reader = reopened.tablets().pin_read(tablet, &snapshot).unwrap();
        let rows = reader.get_many(&[b"key"]).unwrap();
        assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), b"new");
    }

    #[test]
    fn checkpoint_does_not_hide_damaged_tablet_metadata() {
        let directory = tempfile::tempdir().unwrap();
        {
            let instance = StorageEngine::open(directory.path()).unwrap();
            instance.allocate_test_tablet();
            instance.checkpoint().unwrap();
        }
        tear_latest_tablet_root(directory.path());
        assert!(matches!(
            StorageEngine::open_existing(directory.path()),
            Err(Error::Tablet(tablet_storage::Error::Store(_)))
        ));
    }

    fn tear_latest_tablet_root(directory: &std::path::Path) {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(directory.join("tablet/manifest"))
            .unwrap();
        file.write_all(&[0; 8]).unwrap();
        file.sync_all().unwrap();
    }

    #[test]
    fn ongoing_commits_do_not_starve_physical_history_compaction() {
        let directory = tempfile::tempdir().unwrap();
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let tablet = instance.allocate_test_tablet();
            let busy = instance.allocate_test_tablet();
            let engine = instance.transaction_engine();
            let mut maintenance = Maintenance::default();
            let mut write = |tablet, value| {
                let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                let statement = engine.begin_statement(&tx).unwrap();
                engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        tablet,
                        &[Mutation::put(b"key", &[value])],
                    )
                    .unwrap();
                engine.end_statement(&tx, &statement, false).unwrap();
                let version = engine.commit(&tx).unwrap();
                maintenance.tick(&instance, version).unwrap();
            };
            write(tablet, 1);
            let old = engine.snapshot(None).unwrap();
            for value in 2..=5 {
                write(tablet, value);
            }
            let reader = instance.tablets().pin_read(tablet, &old).unwrap();
            assert_eq!(
                &*reader.get_many(&[b"key"]).unwrap()[0]
                    .as_ref()
                    .unwrap()
                    .value,
                &[1]
            );
            drop(reader);
            drop(old);
            instance
                .tablets()
                .resume_resident_eviction(engine, tablet, Instant::now() + Duration::from_secs(10))
                .unwrap();
            assert!(!engine.tablets_for_freeze(0).unwrap().contains(&tablet));
            for value in 6..=9 {
                write(busy, value);
            }
            assert!(
                instance
                    .tablets()
                    .pin(tablet)
                    .unwrap()
                    .versions()
                    .unwrap()
                    .count()
                    <= 2
            );
            tablet
        };
        let instance = StorageEngine::open_existing(directory.path()).unwrap();
        let snapshot = instance.transaction_engine().snapshot(None).unwrap();
        let reader = instance.tablets().pin_read(tablet, &snapshot).unwrap();
        assert_eq!(
            &*reader.get_many(&[b"key"]).unwrap()[0]
                .as_ref()
                .unwrap()
                .value,
            &[5]
        );
        assert!(
            instance
                .tablets()
                .pin(tablet)
                .unwrap()
                .versions()
                .unwrap()
                .count()
                <= 2
        );
    }

    #[test]
    fn checkpointed_pending_deltas_recover_and_release_the_decision_during_quiet_maintenance() {
        let directory = tempfile::tempdir().unwrap();
        let columns = |pairs: &[(u32, u8)]| {
            let mut image = (-1_i32).to_be_bytes().to_vec();
            image.extend((pairs.len() as u32).to_be_bytes());
            for &(id, value) in pairs {
                image.extend(id.to_be_bytes());
                image.extend(2_u32.to_be_bytes());
                image.push(value);
            }
            image
        };
        let expected = columns(&[(16, 2), (17, 3), (18, 1)]);
        let (tablet, id, commit) = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let tablet = instance.allocate_test_tablet();
            let engine = instance.transaction_engine();
            engine.set_memory_budget(0);
            let write = |tx, mutation| {
                let stmt = engine.begin_statement(tx).unwrap();
                engine.write_statement_batch(tx, &stmt, tablet, &[mutation]).unwrap();
                engine.end_statement(tx, &stmt, false).unwrap();
            };
            let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let base = columns(&[(16, 1), (17, 1), (18, 1)]);
            write(&seed, Mutation::put(b"k", &base));
            engine.commit(&seed).unwrap();
            instance.checkpoint().unwrap();
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let first = columns(&[(16, 2)]);
            let before = columns(&[(16, 1)]);
            write(&tx, Mutation::patch_columns(b"k", &first, &before));
            instance.checkpoint().unwrap();
            let save = engine.savepoint(&tx).unwrap();
            let canceled = columns(&[(18, 9)]);
            let before_cancel = columns(&[(18, 1)]);
            write(&tx, Mutation::patch_columns(b"k", &canceled, &before_cancel));
            instance.checkpoint().unwrap();
            engine.rollback_to(&tx, &save).unwrap();
            let second = columns(&[(17, 3)]);
            let before_second = columns(&[(17, 1)]);
            write(&tx, Mutation::patch_columns(b"k", &second, &before_second));
            instance.checkpoint().unwrap();
            let own = engine.snapshot(Some(&tx)).unwrap();
            let read = instance.tablets().pin_read(tablet, &own).unwrap();
            assert_eq!(read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), &expected);
            let id = tx.id();
            let commit = engine.commit(&tx).unwrap();
            assert!(commit > instance.tablets().pin(tablet).unwrap().coverage().unwrap().through);
            (tablet, id, commit)
        };
        let instance = StorageEngine::open_existing(directory.path()).unwrap();
        let engine = instance.transaction_engine();
        assert!(!engine.tablets_for_publication().unwrap().contains(&tablet));
        let snap = engine.snapshot(None).unwrap();
        let old = instance.tablets().pin_read(tablet, &snap).unwrap();
        let applied = engine.applied_wal_position(0).unwrap();
        let has_tx = || instance.tablets().recovery_records().unwrap().unwrap().entries.keys().any(|key|
            transaction::CheckpointRecords::is_transaction_key(key) && key[1..] == id.0.to_be_bytes());
        for _ in 0..4 { instance.maintain(0).unwrap(); }
        assert!(instance.tablets().pin(tablet).unwrap().coverage().unwrap().through >= commit);
        assert_eq!(old.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), &expected);
        assert!(has_tx());
        drop(old);
        drop(snap);
        for _ in 0..4 { instance.maintain(0).unwrap(); }
        assert_eq!(engine.applied_wal_position(0).unwrap(), applied);
        assert!(!has_tx());
        let snap = engine.snapshot(None).unwrap();
        let read = instance.tablets().pin_read(tablet, &snap).unwrap();
        assert_eq!(read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), &expected);
    }

    #[test]
    fn held_snapshot_reads_retired_unflushed_tablet_after_checkpoint_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let id = transaction::SnapshotId(std::num::NonZeroU64::new(42).unwrap());
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let tablet = instance.allocate_test_tablet();
            let engine = instance.transaction_engine();
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let stmt = engine.begin_statement(&tx).unwrap();
            engine.write_statement_batch(&tx, &stmt, tablet, &[Mutation::put(b"k", b"before retirement")]).unwrap();
            engine.end_statement(&tx, &stmt, false).unwrap();
            engine.commit(&tx).unwrap();
            let hold = engine.begin(Isolation::ReadCommitted, false).unwrap();
            engine.stage_hold_snapshot(&hold, id, transaction::SnapshotPoint::Commit).unwrap();
            instance.commit(&hold).unwrap();
            instance.retire_test_tablet(tablet);
            assert!(instance.tablets().pin(tablet).unwrap().coverage().is_none());
            let frozen = engine.freeze_tablet(tablet, 0).unwrap();
            assert!(matches!(instance.tablets().publish(frozen), Err(tablet_storage::Error::InvalidExport)));
            instance.checkpoint().unwrap();
            assert!(instance.tablets().pin(tablet).unwrap().coverage().is_some());
            tablet
        };
        let instance = StorageEngine::open_existing(directory.path()).unwrap();
        let engine = instance.transaction_engine();
        let held = engine.open_held_snapshot(id).unwrap().unwrap();
        let read = instance.tablets().pin_read(tablet, &held).unwrap();
        assert_eq!(read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"before retirement");
        let current = engine.snapshot(None).unwrap();
        let read = instance.tablets().pin_read(tablet, &current).unwrap();
        assert!(read.get_many(&[b"k"]).unwrap()[0].is_none());
    }

    #[test]
    fn retirement_must_be_in_the_selected_checkpoint_before_physically_reclaiming() {
        let directory = tempfile::tempdir().unwrap();
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            instance.checkpoint().unwrap();
            let tablet = instance.allocate_test_tablet();
            let engine = instance.transaction_engine();
            let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let statement = engine.begin_statement(&writer).unwrap();
            let keys: Vec<_> = (0..=RETIRED_METADATA_BATCH.get()).map(usize::to_be_bytes).collect();
            let rows: Vec<_> = keys
                .iter()
                .map(|key| Mutation::put(key, b"value"))
                .collect();
            engine
                .write_statement_batch(&writer, &statement, tablet, &rows)
                .unwrap();
            engine.end_statement(&writer, &statement, false).unwrap();
            engine.commit(&writer).unwrap();
            drop(statement);
            instance
                .tablets()
                .flush_and_reclaim(engine, tablet, 0, Instant::now() + Duration::from_secs(10))
                .result
                .unwrap();
            instance.retire_test_tablet(tablet);
            engine
                .advance_history_floor(engine.snapshot(None).unwrap().version())
                .unwrap();
            assert!(engine.can_release_tablet(tablet).unwrap());

            // A drop can publish after the maintenance worker chose the
            // checkpoint, but before it visits the retired roots.
            Maintenance::default().reclaim_retired(&instance).unwrap();
            assert!(instance.tablets().pin(tablet).is_ok());
            tablet
        };

        let instance = StorageEngine::open_existing(directory.path()).unwrap();
        Maintenance::default().reclaim_retired(&instance).unwrap();
        assert!(instance.tablets().pin(tablet).is_ok());

        instance.checkpoint().unwrap();
        Maintenance::default().reclaim_retired(&instance).unwrap();
        assert!(matches!(
            instance.tablets().pin(tablet),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
        ));
        // One bounded pass leaves a tombstone until the last stored row is removed.
        assert!(matches!(
            instance.tablets().register(tablet),
            Err(tablet_storage::Error::StaleRoot)
        ));
        drop(instance);

        let reopened = StorageEngine::open_existing(directory.path()).unwrap();
        Maintenance::default().reclaim_retired(&reopened).unwrap();
        assert!(matches!(
            reopened.tablets().pin(tablet),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
        ));
    }

    #[test]
    fn flushes_earlier_commits_while_a_later_wal_group_is_pending() {
        let directory = tempfile::tempdir().unwrap();
        let instance = StorageEngine::open(directory.path()).unwrap();
        let tablet = instance.allocate_test_tablet();
        let engine = instance.transaction_engine();
        let payload = vec![0x42; 1024 * 1024];
        for key in 0..18_u8 {
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let statement = engine.begin_statement(&tx).unwrap();
            instance
                .tablets()
                .insert_batch(
                    engine,
                    &tx,
                    &statement,
                    tablet.into(),
                    &[Mutation::insert(&[key], &payload)],
                )
                .unwrap();
            engine.end_statement(&tx, &statement, false).unwrap();
            engine.commit(&tx).unwrap();
        }
        let pending = instance
            .stream
            .submit_for_apply(b"held apply", 0)
            .unwrap()
            .wait()
            .unwrap();
        let cutoff = engine.applied_wal_position(0).unwrap();
        assert!(cutoff.curr_lsn >= wal::BLOCK_SIZE);

        Maintenance::default().tick(&instance, 0).unwrap();
        let installed = instance.tablets().pin(tablet).unwrap().coverage().unwrap();
        assert_eq!(installed.replay_lsn, cutoff.curr_lsn);
        assert_eq!(installed.through, cutoff.prev_scn);
        assert_eq!(
            instance.stream.applied_tail(),
            Err(wal::Error::ApplyPending)
        );
        pending.mark_applied().unwrap();
    }
}
