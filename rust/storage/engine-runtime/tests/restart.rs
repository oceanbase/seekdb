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

use engine_runtime::{Instance, Standby};
use std::time::{Duration, Instant};
use transaction::{Isolation, Mutation, TabletId};

fn insert(instance: &Instance, tablet: TabletId, key: &[u8], value: &[u8], commit: bool) {
    let engine = instance.engine();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    instance
        .tablets()
        .insert_batch(
            engine,
            &tx,
            &statement,
            tablet.into(),
            &[Mutation::insert(key, value)],
        )
        .unwrap();
    engine.end_statement(&tx, &statement, false).unwrap();
    if commit {
        engine.commit(&tx).unwrap();
    } else {
        engine.abort(&tx).unwrap();
    }
}

#[test]
fn restart_combines_checkpoint_tablet_and_wal_tail() {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "write_before_exit"])
        .env("SEEKDB_TEST_RUNTIME_DIRECTORY", dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
    let instance = Instance::open(dir.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(table.definition, b"event schema");
    assert!(instance.find_table(&snapshot, "dropped").unwrap().is_none());
    let tail = instance.find_table(&snapshot, "tail").unwrap().unwrap();
    assert_ne!(tail.tablet, table.tablet);
    assert_eq!(tail.definition, b"new schema");
    assert!(instance.tablets().pin(tail.tablet).is_ok());
    let read = instance
        .tablets()
        .pin_read(table.tablet, &snapshot)
        .unwrap();
    let rows = read
        .get_many(&[b"on disk", b"in wal", b"aborted", &[17]])
        .unwrap();
    assert_eq!(&*rows[0].as_ref().unwrap().value, b"first");
    assert_eq!(&*rows[1].as_ref().unwrap().value, b"second");
    assert!(rows[2].is_none());
    assert_eq!(&*rows[3].as_ref().unwrap().value, vec![0x42; 1024 * 1024]);
}

#[test]
fn startup_requires_tablet_roots_to_match_installed_wal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let instance = Instance::open(path).unwrap();
    let tablet = instance.create_table("events", b"schema").unwrap();
    insert(&instance, tablet, b"old", b"before checkpoint", true);
    instance.checkpoint().unwrap();
    let old_position = instance.engine().applied_wal_position(0).unwrap();
    drop(instance);

    let wal = path.join("wal");
    let old_wal = path.join("old-wal");
    std::fs::create_dir(&old_wal).unwrap();
    for entry in std::fs::read_dir(&wal).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), old_wal.join(entry.file_name())).unwrap();
    }

    let instance = Instance::open_existing(path).unwrap();
    insert(&instance, tablet, b"new", b"after checkpoint", true);
    instance
        .tablets()
        .flush(instance.engine(), tablet)
        .unwrap()
        .unwrap();
    let current_position = instance.engine().applied_wal_position(0).unwrap();
    let invalid_positions = [
        ("wrong-scn", current_position.curr_lsn),
        ("inside-record", old_position.curr_lsn - 1),
    ];
    for (name, lsn) in invalid_positions {
        let store = tablet_storage::TabletStore::open(&path.join(name)).unwrap();
        for root in instance.tablets().pin_all().unwrap() {
            let (through, replay_lsn) = if root.id() == tablet {
                (old_position.prev_scn, lsn)
            } else {
                (current_position.prev_scn, current_position.curr_lsn)
            };
            let mut image = Vec::new();
            root.write_image(&mut image, through, replay_lsn).unwrap();
            store.read_image(root.id(), image.as_slice()).unwrap();
        }
    }
    // The physical root is durable, but the transaction checkpoint is still the first one.
    drop(instance);
    let current_wal = path.join("current-wal");
    std::fs::rename(&wal, &current_wal).unwrap();
    std::fs::rename(old_wal, &wal).unwrap();
    assert!(
        matches!(
            Instance::open_existing(path),
            Err(engine_runtime::Error::TabletWalMismatch(root)) if root.tablet == tablet
        ),
        "startup admitted a root from beyond WAL end"
    );

    std::fs::rename(&wal, path.join("rejected-wal")).unwrap();
    std::fs::rename(current_wal, &wal).unwrap();
    let tablets = path.join("tablet");
    let current_tablets = path.join("current-tablets");
    std::fs::rename(&tablets, &current_tablets).unwrap();
    for (name, lsn) in invalid_positions {
        let invalid = path.join(name);
        std::fs::rename(&invalid, &tablets).unwrap();
        assert!(
            matches!(
                Instance::open_existing(path),
                Err(engine_runtime::Error::TabletWalMismatch(root))
                    if root.tablet == tablet && root.replay_lsn == lsn
            ),
            "startup accepted {name} at LSN {lsn}"
        );
        std::fs::rename(&tablets, &invalid).unwrap();
    }
    std::fs::rename(current_tablets, &tablets).unwrap();

    let instance = Instance::open_existing(path).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    let reader = instance.tablets().pin_read(tablet, &snapshot).unwrap();
    let rows = reader.get_many(&[b"old", b"new"]).unwrap();
    assert_eq!(&*rows[0].as_ref().unwrap().value, b"before checkpoint");
    assert_eq!(&*rows[1].as_ref().unwrap().value, b"after checkpoint");
}

#[test]
fn startup_rejects_missing_live_table_and_index_roots() {
    for remove_index in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let base = instance.create_table("events", b"event schema").unwrap();
        let snapshot = instance.engine().snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
        instance
            .create_index("events", table.write_target(), b"idx", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(snapshot);
        let snapshot = instance.engine().snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
        let missing = if remove_index {
            table.indexes[0].tablet
        } else {
            base
        };
        drop(snapshot);

        // The checkpoint carries the catalog, but there are no flushed rows
        // whose coverage would prove that this empty tablet must exist.
        instance.checkpoint().unwrap();
        instance
            .tablets()
            .remove_retired_tablet(missing, std::num::NonZeroUsize::MIN)
            .unwrap();
        drop(instance);
        assert!(
            matches!(
                Instance::open(dir.path()),
                Err(engine_runtime::Error::Tablet(tablet_storage::Error::UnregisteredTablet(id)))
                    if id == missing
            ),
            "startup accepted a missing root for {missing:?}"
        );
    }
}

#[test]
fn startup_finishes_bootstrapping_an_empty_wal() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("wal");
    std::fs::create_dir(&wal).unwrap();
    let env = wal::Env::new(wal.to_str().unwrap(), 0);
    env.start().unwrap();
    env.create(
        wal::BaseInfo {
            curr_lsn: 0,
            prev_lsn: 0,
            prev_scn: 0,
            prev_log_id: 0,
            prev_accumulated_checksum: 0,
        },
        0,
    )
    .unwrap();
    env.stop();

    let instance = Instance::open(dir.path()).unwrap();
    let tablet = instance.create_table("events", b"event schema").unwrap();
    drop(instance);
    let instance = Instance::open_existing(dir.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    assert_eq!(
        instance
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .tablet,
        tablet,
    );
}

#[test]
fn startup_does_not_bootstrap_tablets_at_a_recycled_wal_position() {
    let directory = tempfile::tempdir().unwrap();
    let wal = directory.path().join("wal");
    std::fs::create_dir(&wal).unwrap();
    let env = wal::Env::new(wal.to_str().unwrap(), 0);
    env.start().unwrap();
    env.create(
        wal::BaseInfo {
            curr_lsn: wal::BLOCK_SIZE,
            prev_lsn: 64,
            prev_scn: 1,
            prev_log_id: 1,
            prev_accumulated_checksum: 7,
        },
        0,
    )
    .unwrap();
    env.stop();

    assert!(Instance::open(directory.path()).is_err());
    assert!(!directory.path().join("tablet").exists());
}

#[test]
fn truncating_a_table_replaces_all_roots_and_keeps_older_reads() {
    let dir = tempfile::tempdir().unwrap();
    let (new_ids, old_ids) = {
        let instance = Instance::open(dir.path()).unwrap();
        let engine = instance.engine();
        let old_base = instance.create_table("events", b"schema").unwrap();
        insert(&instance, old_base, b"key", b"value", true);
        for name in [b"one".as_slice(), b"two".as_slice()] {
            let read = engine.snapshot(None).unwrap();
            let table = instance.find_table(&read, "events").unwrap().unwrap();
            instance
                .create_index("events", table.write_target(), name, 2, true, |key, _| {
                    Ok(Some(key.to_vec()))
                })
                .unwrap();
        }
        let old = engine.snapshot(None).unwrap();
        let previous = instance.find_table(&old, "events").unwrap().unwrap();
        let old_ids: Vec<_> = std::iter::once(old_base)
            .chain(previous.indexes.iter().map(|index| index.tablet))
            .collect();
        let mut maintenance = engine_runtime::Maintenance::default();
        maintenance.tick(&instance, old.version()).unwrap();

        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        engine
            .write_statement_batch(
                &writer,
                &statement,
                previous.write_target(),
                &[Mutation::put(b"active", b"pending")],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        assert!(matches!(
            instance.truncate_table("events"),
            Err(engine_runtime::Error::Transaction(
                transaction::Error::Conflict
            ))
        ));
        engine.abort(&writer).unwrap();

        let new_base = instance.truncate_table("events").unwrap();
        let latest = engine.snapshot(None).unwrap();
        let table = instance.find_table(&latest, "events").unwrap().unwrap();
        assert_eq!(table.tablet, new_base);
        assert_eq!(table.definition, previous.definition);
        assert!(table.revision > previous.revision);
        assert_eq!(table.indexes.len(), 2);
        let new_ids: Vec<_> = std::iter::once(new_base)
            .chain(table.indexes.iter().map(|index| index.tablet))
            .collect();
        assert!(new_ids.windows(2).all(|pair| pair[0] < pair[1]));
        for id in &new_ids {
            assert!(!old_ids.contains(id));
            let read = instance.tablets().pin_read(*id, &latest).unwrap();
            assert!(read.get_many(&[b"key"]).unwrap()[0].is_none());
        }
        for id in &old_ids {
            let read = instance.tablets().pin_read(*id, &old).unwrap();
            assert!(read.get_many(&[b"key"]).unwrap()[0].is_some());
        }
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        assert_eq!(
            engine.write_statement_batch(
                &writer,
                &statement,
                previous.write_target(),
                &[Mutation::put(b"key", b"stale")],
            ),
            Err(transaction::Error::StaleWrite)
        );
        engine.end_statement(&writer, &statement, true).unwrap();
        engine.abort(&writer).unwrap();
        insert(&instance, new_base, b"key", b"replacement", true);
        (new_ids, old_ids)
    };

    let instance = Instance::open_existing(dir.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(table.tablet, new_ids[0]);
    assert_eq!(
        [table.indexes[0].tablet, table.indexes[1].tablet],
        new_ids[1..]
    );
    let read = instance
        .tablets()
        .pin_read(table.tablet, &snapshot)
        .unwrap();
    assert_eq!(
        &*read.get_many(&[b"key"]).unwrap()[0].as_ref().unwrap().value,
        b"replacement"
    );
    let next = instance.create_table("other", b"schema").unwrap();
    assert!(next > *new_ids.last().unwrap());
    let mut maintenance = engine_runtime::Maintenance::default();
    for _ in 0..6 {
        maintenance.tick(&instance, snapshot.version()).unwrap();
    }
    for retired in old_ids {
        assert!(matches!(
            instance.tablets().pin(retired),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == retired
        ));
    }
}

#[test]
fn dropping_a_database_reclaims_its_table_and_index_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let app = engine_runtime::TableName {
        database: "app",
        table: "events",
    };
    let neighbor = engine_runtime::TableName {
        database: "app_next",
        table: "events",
    };
    let (base, retired_index, neighbor_tablet) = {
        let instance = Instance::open(dir.path()).unwrap();
        instance.create_database("app").unwrap();
        instance.create_database("app_next").unwrap();
        let base = instance.create_table(app, b"schema").unwrap();
        let neighbor_tablet = instance.create_table(neighbor, b"schema").unwrap();
        insert(&instance, base, b"key", b"value", true);
        let snapshot = instance.engine().snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, app).unwrap().unwrap();
        instance
            .create_index(app, table.write_target(), b"idx", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(snapshot);
        let snapshot = instance.engine().snapshot(None).unwrap();
        let index = instance
            .find_table(&snapshot, app)
            .unwrap()
            .unwrap()
            .indexes[0]
            .tablet;
        engine_runtime::Maintenance::default()
            .tick(&instance, snapshot.version())
            .unwrap();
        instance.drop_database("app").unwrap();
        assert!(instance.database_exists(&snapshot, "app").unwrap());
        let old = instance.tablets().pin_read(index, &snapshot).unwrap();
        assert!(old.get_many(&[b"key"]).unwrap()[0].is_some());
        (base, index, neighbor_tablet)
    };

    let instance = Instance::open_existing(dir.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    assert!(!instance.database_exists(&snapshot, "app").unwrap());
    assert_eq!(
        instance
            .find_table(&snapshot, neighbor)
            .unwrap()
            .unwrap()
            .tablet,
        neighbor_tablet
    );
    let mut maintenance = engine_runtime::Maintenance::default();
    for _ in 0..5 {
        maintenance.tick(&instance, snapshot.version()).unwrap();
    }
    for retired in [base, retired_index] {
        assert!(matches!(
            instance.tablets().pin(retired),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == retired
        ));
    }
}

#[test]
fn standby_seeds_from_physical_roots_and_resumes_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let primary_path = directory.path().join("primary");
    let primary = Instance::open(&primary_path).unwrap();
    let destination = directory.path().join("standby");
    let tablet = primary.create_table("events", b"initial").unwrap();
    insert(&primary, tablet, b"flushed", b"baseline", true);
    let payload = vec![0x42; 1024 * 1024];
    for index in 0..18_u8 {
        insert(&primary, tablet, &[index], &payload, true);
    }
    primary
        .tablets()
        .flush_and_reclaim(
            primary.engine(),
            tablet,
            0,
            Instant::now() + Duration::from_secs(10),
        )
        .result
        .unwrap();
    assert!(primary.checkpoint().unwrap() >= wal::BLOCK_SIZE);

    let baseline = primary.capture_baseline().unwrap();
    baseline.seed(&destination).unwrap();
    let mut standby = Standby::open(&destination).unwrap();
    let base = standby.verify().unwrap();
    assert!(base.curr_lsn > wal::BLOCK_SIZE);
    assert_ne!(base.curr_lsn % wal::BLOCK_SIZE, 0);
    drop(standby);
    assert!(matches!(
        Instance::open(&destination),
        Err(engine_runtime::Error::StandbyRole)
    ));
    assert!(matches!(
        baseline.seed(&destination),
        Err(engine_runtime::Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    let empty = directory.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(matches!(
        baseline.seed(&empty),
        Err(engine_runtime::Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);

    insert(&primary, tablet, b"tail", b"after backup", true);
    let tail_tablet = primary.create_table("tail", b"new").unwrap();
    insert(&primary, tail_tablet, b"new", b"tail tablet", true);
    for index in 20..38_u8 {
        insert(&primary, tablet, &[index], &payload, true);
    }
    assert!(primary.checkpoint().unwrap() <= base.curr_lsn);
    let mut standby = Standby::open(&destination).unwrap();
    let end = baseline.catch_up(&mut standby).unwrap();
    assert!(end.curr_lsn > base.curr_lsn + wal::BLOCK_SIZE);
    assert_eq!(standby.verify().unwrap(), end);
    drop(standby);

    let mut standby = Standby::open(&destination).unwrap();
    assert_eq!(standby.verify().unwrap(), end);
    assert_eq!(baseline.catch_up(&mut standby).unwrap(), end);
    insert(&primary, tablet, b"resume", b"after restart", true);
    let resumed = baseline.catch_up(&mut standby).unwrap();
    assert!(resumed.curr_lsn > end.curr_lsn);
    assert_eq!(standby.verify().unwrap(), resumed);
    assert!(matches!(
        standby.switchover(&primary_path),
        Err(engine_runtime::Error::Io(_))
    ));

    insert(&primary, tablet, b"before stop", b"final tail", true);
    drop(baseline);
    drop(primary);
    let standby = Standby::open(&destination).unwrap();
    assert!(standby.switchover(&primary_path).unwrap().curr_lsn > resumed.curr_lsn);
    assert!(matches!(
        Instance::open(&primary_path),
        Err(engine_runtime::Error::DemotedRole)
    ));
    let promoted = Instance::open(&destination).unwrap();
    insert(&promoted, tablet, b"promoted", b"new primary", true);
    drop(promoted);

    let promoted = Instance::open(&destination).unwrap();
    let snapshot = promoted.engine().snapshot(None).unwrap();
    assert_eq!(
        promoted
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .tablet,
        tablet
    );
    assert_eq!(
        promoted
            .find_table(&snapshot, "tail")
            .unwrap()
            .unwrap()
            .tablet,
        tail_tablet
    );
    let read = promoted.tablets().pin_read(tablet, &snapshot).unwrap();
    let rows = read
        .get_many(&[b"flushed", b"tail", b"resume", b"before stop", b"promoted"])
        .unwrap();
    for (row, expected) in rows.into_iter().zip([
        b"baseline".as_slice(),
        b"after backup",
        b"after restart",
        b"final tail",
        b"new primary",
    ]) {
        assert_eq!(&*row.unwrap().value, expected);
    }
    let read = promoted.tablets().pin_read(tail_tablet, &snapshot).unwrap();
    assert_eq!(
        &*read.get_many(&[b"new"]).unwrap()[0].as_ref().unwrap().value,
        b"tail tablet"
    );
}

#[test]
fn write_before_exit() {
    let Some(dir) = std::env::var_os("SEEKDB_TEST_RUNTIME_DIRECTORY") else {
        return;
    };
    let instance = Instance::open(std::path::Path::new(&dir)).unwrap();
    assert!(Instance::open(std::path::Path::new(&dir)).is_err());
    let tablet = instance.create_table("events", b"event schema").unwrap();
    let dropped = instance.create_table("dropped", b"old schema").unwrap();
    assert!(matches!(
        instance.create_table("events", b"duplicate"),
        Err(engine_runtime::Error::TableExists)
    ));
    insert(&instance, tablet, b"on disk", b"first", true);
    instance
        .tablets()
        .flush_and_reclaim(
            instance.engine(),
            tablet,
            0,
            Instant::now() + Duration::from_secs(5),
        )
        .result
        .unwrap();
    let payload = vec![0x42; 1024 * 1024];
    for index in 0..18_u8 {
        insert(&instance, tablet, &[index], &payload, true);
    }
    assert!(instance.checkpoint().unwrap() >= wal::BLOCK_SIZE);
    let previous = instance.engine().snapshot(None).unwrap();
    assert_eq!(instance.drop_table("dropped").unwrap(), dropped);
    assert_eq!(
        instance
            .find_table(&previous, "dropped")
            .unwrap()
            .unwrap()
            .tablet,
        dropped
    );
    instance.create_table("tail", b"new schema").unwrap();
    insert(&instance, tablet, b"in wal", b"second", true);
    insert(&instance, tablet, b"aborted", b"third", false);
    // Simulate loss of the process without running Instance::drop.
    std::process::exit(42);
}

#[test]
fn maintenance_preserves_a_retired_root_until_its_reader_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let tablet = instance.create_table("events", b"event schema").unwrap();
    insert(&instance, tablet, b"k", b"v", true);

    let mut maintenance = engine_runtime::Maintenance::default();
    let pinned = instance.engine().snapshot(None).unwrap();
    let tick = |stage: &str, maintenance: &mut engine_runtime::Maintenance| {
        let current = instance.engine().snapshot(None).unwrap().version();
        maintenance
            .tick(&instance, current)
            .unwrap_or_else(|error| panic!("{stage}: {error:?}"));
    };
    tick("before drop", &mut maintenance);
    instance.drop_table("events").unwrap();
    for _ in 0..4 {
        tick("pinned reader", &mut maintenance);
    }
    let read = instance.tablets().pin_read(tablet, &pinned).unwrap();
    assert_eq!(
        &*read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value,
        b"v"
    );
    drop(read);
    drop(pinned);

    for _ in 0..4 {
        tick("reader released", &mut maintenance);
    }
    assert!(matches!(
        instance.tablets().pin(tablet),
        Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
    ));
    drop(instance);
    let reopened = Instance::open(dir.path()).unwrap();
    let current = reopened.engine().snapshot(None).unwrap();
    assert!(reopened.find_table(&current, "events").unwrap().is_none());
}

#[test]
fn catalog_revision_fences_old_writers_after_replay() {
    use engine_runtime::Error;
    use transaction::Error as TxError;

    let dir = tempfile::tempdir().unwrap();
    let verify_stale = |instance: &Instance, old_target| {
        let engine = instance.engine();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        let error = engine
            .write_statement_batch(
                &tx,
                &statement,
                old_target,
                &[Mutation::put(b"stale", b"should not publish")],
            )
            .unwrap_err();
        assert_eq!(error, TxError::StaleSchema);
        engine.end_statement(&tx, &statement, true).unwrap();
        engine.abort(&tx).unwrap();
    };
    let old_target = {
        let instance = Instance::open(dir.path()).unwrap();
        let engine = instance.engine();
        instance.create_table("events", b"old layout").unwrap();
        let old_view = engine.snapshot(None).unwrap();
        let old = instance.find_table(&old_view, "events").unwrap().unwrap();

        let active = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&active).unwrap();
        engine
            .write_statement_batch(
                &active,
                &statement,
                old.write_target(),
                &[Mutation::put(b"k", b"v")],
            )
            .unwrap();
        engine.end_statement(&active, &statement, false).unwrap();
        assert!(matches!(
            instance.revise_table("events", old.revision, b"new metadata"),
            Err(Error::Transaction(TxError::Conflict))
        ));
        engine.commit(&active).unwrap();
        instance.checkpoint().unwrap();
        instance
            .revise_table("events", old.revision, b"new metadata")
            .unwrap();
        let previous = instance.find_table(&old_view, "events").unwrap().unwrap();
        assert_eq!(previous.definition, b"old layout");
        assert_eq!(previous.revision, old.revision);
        assert!(matches!(
            instance.revise_table("events", old.revision, b"lost update"),
            Err(Error::Transaction(TxError::StaleSchema))
        ));
        verify_stale(&instance, previous.write_target());
        old.write_target()
    };

    for _ in 0..2 {
        let instance = Instance::open(dir.path()).unwrap();
        verify_stale(&instance, old_target);
        let engine = instance.engine();
        let snapshot = engine.snapshot(None).unwrap();
        let current = instance.find_table(&snapshot, "events").unwrap().unwrap();
        assert_eq!(current.definition, b"new metadata");
        assert!(Some(current.revision) > old_target.schema_version);
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(
                &tx,
                &statement,
                current.write_target(),
                &[Mutation::put(b"k", b"updated")],
            )
            .unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap();
        instance.checkpoint().unwrap();
    }
}

#[test]
fn index_backfill_catches_writes_before_cutover_and_recovers_them() {
    backfill_catches_writes(false);
    backfill_catches_writes(true);
}

fn backfill_catches_writes(fulltext: bool) {
    use engine_runtime::{Error, IndexDefinition, IndexKind};
    use std::sync::mpsc;
    use std::thread;

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let tablet = instance.create_table("events", b"schema").unwrap();
    insert(&instance, tablet, b"a", b"old", true);
    insert(&instance, tablet, b"b", b"removed", true);
    let pinned = instance.engine().snapshot(None).unwrap();
    let old = instance.find_table(&pinned, "events").unwrap().unwrap();
    // This transaction started before the source snapshot.
    let engine = instance.engine();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    engine
        .write_statement_batch(
            &writer,
            &statement,
            old.write_target(),
            &[
                Mutation::update(b"a", b"changed", b"old"),
                Mutation::delete_row(b"b", Some(b"b"), b"removed"),
            ],
        )
        .unwrap();
    engine.end_statement(&writer, &statement, false).unwrap();
    let (started, in_backfill) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    thread::scope(|scope| {
        let build = scope.spawn(|| {
            let mut base_paused = false;
            let mut catchup_paused = false;
            let mut pause = move |key: &[u8], value: &[u8]| {
                if key == b"b" && value == b"removed" && !base_paused {
                    base_paused = true;
                    started.send("base").unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                if key == b"a" && value == b"changed" && !catchup_paused {
                    catchup_paused = true;
                    started.send("catchup").unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            };
            let term_key = |key: &[u8], value: &[u8]| [value, key].concat();
            if fulltext {
                instance.create_index_from_rows::<Error>(
                    "events",
                    old.write_target(),
                    IndexDefinition {
                        column: 16,
                        name: b"idx".to_vec(),
                        kind: IndexKind::Fulltext { additional_columns: Vec::new(), parser: b"space".to_vec(), properties: Vec::new() },
                    },
                    || Ok(()),
                    |key, before, after, write| {
                        if let Some(value) = after {
                            pause(key, value);
                        }
                        if before == after {
                            return Ok(());
                        }
                        let doc = [b"doc:".as_slice(), key].concat();
                        if let Some(value) = before {
                            let term = term_key(key, value);
                            write(Mutation::delete_row(&term, Some(&term), key))?;
                            match after {
                                Some(after) => write(Mutation::update(&doc, after, value))?,
                                None => write(Mutation::delete_row(&doc, Some(&doc), value))?,
                            }
                        }
                        if let Some(value) = after {
                            let term = term_key(key, value);
                            write(Mutation::put(&term, key))?;
                            if before.is_none() {
                                write(Mutation::put(&doc, value))?;
                            }
                        }
                        Ok(())
                    },
                )
            } else {
                instance.create_index("events", old.write_target(), b"idx", 16, false, |key, value| {
                    pause(key, value);
                    Ok(Some(term_key(key, value)))
                })
            }
        });
        assert_eq!(
            in_backfill.recv_timeout(Duration::from_secs(5)).unwrap(),
            "base"
        );
        let now = engine.snapshot(None).unwrap();
        assert!(instance
            .find_table(&now, "events")
            .unwrap()
            .unwrap()
            .indexes
            .is_empty());
        if fulltext {
            let mut checks = 0;
            let queued = instance.create_index_from_rows::<Error>(
                "events",
                old.write_target(),
                IndexDefinition {
                    column: 16,
                    name: b"queued".to_vec(),
                    kind: IndexKind::Fulltext { additional_columns: Vec::new(), parser: b"space".to_vec(), properties: Vec::new() },
                },
                || {
                    checks += 1;
                    if checks > 1 {
                        Err(Error::Transaction(transaction::Error::TimedOut))
                    } else {
                        Ok(())
                    }
                },
                |_, _, _, _| panic!("timed-out builder acquired DDL admission"),
            );
            assert!(matches!(queued, Err(Error::Transaction(transaction::Error::TimedOut))));
        }
        engine.commit(&writer).unwrap();
        insert(&instance, tablet, b"c", b"inserted", true);
        // Advancing and reclaiming physical storage must preserve the pinned
        // baseline and post-baseline versions required by reconciliation.
        let mut maintenance = engine_runtime::Maintenance::default();
        maintenance
            .tick(&instance, engine.snapshot(None).unwrap().version())
            .unwrap();
        resume.send(()).unwrap();

        assert_eq!(
            in_backfill.recv_timeout(Duration::from_secs(5)).unwrap(),
            "catchup"
        );
        insert(&instance, tablet, b"d", b"last", true);
        resume.send(()).unwrap();
        build.join().unwrap().unwrap();
    });
    assert!(instance
        .find_table(&pinned, "events")
        .unwrap()
        .unwrap()
        .indexes
        .is_empty());
    drop(pinned);
    drop(instance);

    let reopened = Instance::open(dir.path()).unwrap();
    let snapshot = reopened.engine().snapshot(None).unwrap();
    let current = reopened.find_table(&snapshot, "events").unwrap().unwrap();
    let index = &current.indexes[0];
    let read = reopened
        .tablets()
        .pin_read(index.tablet, &snapshot)
        .unwrap();
    let rows = read
        .get_many(&[b"olda", b"removedb", b"changeda", b"insertedc", b"lastd"])
        .unwrap();
    assert!(rows[0].is_none() && rows[1].is_none());
    assert_eq!(&*rows[2].as_ref().unwrap().value, b"a");
    assert_eq!(&*rows[3].as_ref().unwrap().value, b"c");
    assert_eq!(&*rows[4].as_ref().unwrap().value, b"d");
    if fulltext {
        let duplicate = reopened.create_index_from_rows::<Error>(
            "events",
            old.write_target(),
            IndexDefinition { column: 16, name: b"idx".to_vec(), kind: index.kind.clone() },
            || Ok(()),
            |_, _, _, _| panic!("duplicate index entered backfill"),
        );
        assert!(matches!(duplicate, Err(Error::IndexExists)));
        assert!(matches!(index.kind, IndexKind::Fulltext { .. }));
        let docs = read.get_many(&[b"doc:a", b"doc:b", b"doc:c", b"doc:d"]).unwrap();
        assert_eq!(&*docs[0].as_ref().unwrap().value, b"changed");
        assert!(docs[1].is_none());
        assert_eq!(&*docs[2].as_ref().unwrap().value, b"inserted");
        assert_eq!(&*docs[3].as_ref().unwrap().value, b"last");

        let original = reopened.create_table("replaced", b"original").unwrap();
        let original_snapshot = reopened.engine().snapshot(None).unwrap();
        let original_table = reopened.find_table(&original_snapshot, "replaced").unwrap().unwrap();
        drop(original_snapshot);
        reopened.drop_table("replaced").unwrap();
        let replacement = reopened.create_table("replaced", b"replacement").unwrap();
        assert_ne!(original, replacement);
        let stale = reopened.create_index_from_rows::<Error>(
            "replaced",
            original_table.write_target(),
            IndexDefinition { column: 16, name: b"idx".to_vec(), kind: index.kind.clone() },
            || Ok(()),
            |_, _, _, _| panic!("stale tablet entered backfill"),
        );
        assert!(matches!(stale, Err(Error::Transaction(transaction::Error::StaleSchema))));
    }
}

#[test]
fn removing_an_index_fences_old_writes_and_reclaims_its_tablet_after_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut maintenance = engine_runtime::Maintenance::default();
    let (base, retired, old_revision) = {
        let instance = Instance::open(directory.path()).unwrap();
        let engine = instance.engine();
        let base = instance.create_table("events", b"schema").unwrap();
        insert(&instance, base, b"first", b"value", true);
        let current = engine.snapshot(None).unwrap();
        let table = instance.find_table(&current, "events").unwrap().unwrap();
        instance
            .create_index("events", table.write_target(), b"by_value", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(current);
        let pinned = engine.snapshot(None).unwrap();
        let table = instance.find_table(&pinned, "events").unwrap().unwrap();
        let index = table.indexes[0].tablet;
        maintenance.tick(&instance, pinned.version()).unwrap();

        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        engine
            .write_statement_batch(
                &writer,
                &statement,
                table.write_target(),
                &[Mutation::put(b"second", b"uncommitted")],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        assert!(matches!(
            instance.drop_index("events", b"by_value"),
            Err(engine_runtime::Error::Transaction(
                transaction::Error::Conflict
            ))
        ));
        engine.abort(&writer).unwrap();

        instance.drop_index("events", b"BY_VALUE").unwrap();
        let old_index = instance.tablets().pin_read(index, &pinned).unwrap();
        assert!(old_index.get_many(&[b"first"]).unwrap()[0].is_some());
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        assert_eq!(
            engine.write_statement_batch(
                &writer,
                &statement,
                table.write_target(),
                &[Mutation::put(b"stale", b"stale")],
            ),
            Err(transaction::Error::StaleSchema)
        );
        engine.end_statement(&writer, &statement, true).unwrap();
        engine.abort(&writer).unwrap();
        (base, index, table.revision)
    };

    let instance = Instance::open(directory.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(table.tablet, base);
    assert!(table.indexes.is_empty());
    assert!(table.revision > old_revision);
    assert!(instance
        .tablets()
        .pin_read(base, &snapshot)
        .unwrap()
        .get_many(&[b"first"])
        .unwrap()[0]
        .is_some());
    for _ in 0..4 {
        maintenance.tick(&instance, snapshot.version()).unwrap();
    }
    assert!(matches!(
        instance.tablets().pin(retired),
        Err(tablet_storage::Error::UnregisteredTablet(id)) if id == retired
    ));
}

#[test]
fn unique_backfill_replays_key_transfers_in_both_catchup_passes() {
    use std::{sync::mpsc, thread, time::Duration};

    let directory = tempfile::tempdir().unwrap();
    {
        let instance = Instance::open(directory.path()).unwrap();
        let engine = instance.engine();
        let base = instance.create_table("events", b"schema").unwrap();
        insert(&instance, base, b"a", b"original", true);
        insert(&instance, base, b"z", b"moved", true);
        let snapshot = engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
        let (entered, wait_for_build) = mpsc::channel();
        let (finished, wait_for_write) = mpsc::channel();

        thread::scope(|scope| {
            let build = scope.spawn(|| {
                let mut initial_paused = false;
                let mut catchup_paused = false;
                instance.create_index(
                    "events",
                    table.write_target(),
                    b"unique_value",
                    2,
                    true,
                    move |_, value| {
                        if !initial_paused {
                            initial_paused = true;
                            entered.send("initial").unwrap();
                            wait_for_write.recv_timeout(Duration::from_secs(5)).unwrap();
                        } else if value == b"other" && !catchup_paused {
                            catchup_paused = true;
                            entered.send("catchup").unwrap();
                            wait_for_write.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        Ok(Some(value.to_vec()))
                    },
                )
            });
            assert_eq!(
                wait_for_build.recv_timeout(Duration::from_secs(5)).unwrap(),
                "initial"
            );
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let statement = engine.begin_statement(&tx).unwrap();
            engine
                .write_statement_batch(
                    &tx,
                    &statement,
                    table.write_target(),
                    &[
                        Mutation::update(b"a", b"moved", b"original"),
                        Mutation::update(b"z", b"other", b"moved"),
                    ],
                )
                .unwrap();
            engine.end_statement(&tx, &statement, false).unwrap();
            engine.commit(&tx).unwrap();
            finished.send(()).unwrap();

            assert_eq!(
                wait_for_build.recv_timeout(Duration::from_secs(5)).unwrap(),
                "catchup"
            );
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let statement = engine.begin_statement(&tx).unwrap();
            engine
                .write_statement_batch(
                    &tx,
                    &statement,
                    table.write_target(),
                    &[
                        Mutation::update(b"a", b"late", b"moved"),
                        Mutation::put(b"b", b"other"),
                        Mutation::update(b"z", b"moved", b"other"),
                    ],
                )
                .unwrap();
            engine.end_statement(&tx, &statement, false).unwrap();
            engine.commit(&tx).unwrap();
            let mut maintenance = engine_runtime::Maintenance::default();
            maintenance
                .tick(&instance, engine.snapshot(None).unwrap().version())
                .unwrap();
            finished.send(()).unwrap();
            build.join().unwrap().unwrap();
        });
    }

    let instance = Instance::open(directory.path()).unwrap();
    let snapshot = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "events").unwrap().unwrap();
    let [index] = table.indexes.as_slice() else {
        panic!("expected the committed unique index");
    };
    assert_eq!(index.kind, engine_runtime::IndexKind::Secondary { unique: true });
    let read = instance
        .tablets()
        .pin_read(index.tablet, &snapshot)
        .unwrap();
    let rows = read
        .get_many(&[b"original", b"moved", b"other", b"late"])
        .unwrap();
    assert!(rows[0].is_none());
    assert_eq!(&*rows[1].as_ref().unwrap().value, b"z");
    assert_eq!(&*rows[2].as_ref().unwrap().value, b"b");
    assert_eq!(&*rows[3].as_ref().unwrap().value, b"a");
}
