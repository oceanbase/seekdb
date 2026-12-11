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

use super::{Catalog, Ddl, QueryError};
use crate::instance::{Instance, open_metadata};
use storage_engine::Standby;
use std::time::{Duration, Instant};
use transaction::{Isolation, Mutation, TabletId};

fn insert(instance: &Instance, tablet: TabletId, key: &[u8], value: &[u8], commit: bool) {
    let engine = instance.transaction_engine();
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
    let (_, module) = module_path!().split_once("::").unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!("{module}::write_before_exit"))
        .env("SEEKDB_TEST_RUNTIME_DIRECTORY", dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
    let instance = Instance::open(dir.path()).unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(table.definition, b"event schema");
    assert!(Catalog::new(&instance).find_table(&snapshot, "dropped").unwrap().is_none());
    let tail = Catalog::new(&instance).find_table(&snapshot, "tail").unwrap().unwrap();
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
    let tablet = Ddl::new(&instance).create_table("events", b"schema").unwrap();
    insert(&instance, tablet, b"old", b"before checkpoint", true);
    instance.checkpoint().unwrap();
    let old_position = instance.transaction_engine().applied_wal_position(0).unwrap();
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
        .flush(instance.transaction_engine(), tablet)
        .unwrap()
        .unwrap();
    let current_position = instance.transaction_engine().applied_wal_position(0).unwrap();
    let invalid_positions = [
        ("wrong-scn", current_position.curr_lsn),
        ("inside-record", old_position.curr_lsn - 1),
    ];
    for (name, lsn) in invalid_positions {
        let dest = path.join(name);
        let metadata = open_metadata(&dest, true).unwrap();
        let store = tablet_storage::TabletStore::open_with_store(&dest, metadata).unwrap();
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
            Err(storage_engine::Error::TabletWalMismatch(root)) if root.tablet == tablet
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
                Err(storage_engine::Error::TabletWalMismatch(root))
                    if root.tablet == tablet && root.replay_lsn == lsn
            ),
            "startup accepted {name} at LSN {lsn}"
        );
        std::fs::rename(&tablets, &invalid).unwrap();
    }
    std::fs::rename(current_tablets, &tablets).unwrap();

    let instance = Instance::open_existing(path).unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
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
        let base = Ddl::new(&instance).create_table("events", b"event schema").unwrap();
        let snapshot = instance.transaction_engine().snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
        Ddl::new(&instance)
            .create_index("events", (table.id, table.revision), b"idx", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(snapshot);
        let snapshot = instance.transaction_engine().snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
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
                Err(storage_engine::Error::Tablet(tablet_storage::Error::UnregisteredTablet(id)))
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
    let tablet = Ddl::new(&instance).create_table("events", b"event schema").unwrap();
    drop(instance);
    let instance = Instance::open_existing(dir.path()).unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    assert_eq!(
        Catalog::new(&instance)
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
        let engine = instance.transaction_engine();
        let old_base = Ddl::new(&instance).create_table("events", b"schema").unwrap();
        insert(&instance, old_base, b"key", b"value", true);
        for name in [b"one".as_slice(), b"two".as_slice()] {
            let read = engine.snapshot(None).unwrap();
            let table = Catalog::new(&instance).find_table(&read, "events").unwrap().unwrap();
            Ddl::new(&instance)
                .create_index("events", (table.id, table.revision), name, 2, true, |key, _| {
                    Ok(Some(key.to_vec()))
                })
                .unwrap();
        }
        let old = engine.snapshot(None).unwrap();
        let previous = Catalog::new(&instance).find_table(&old, "events").unwrap().unwrap();
        let old_ids: Vec<_> = std::iter::once(old_base)
            .chain(previous.indexes.iter().map(|index| index.tablet))
            .collect();

        instance.maintain(old.version()).unwrap();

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
            Ddl::new(&instance).truncate_table("events"),
            Err(QueryError::Transaction(
                transaction::Error::Conflict
            ))
        ));
        engine.abort(&writer).unwrap();

        let new_base = Ddl::new(&instance).truncate_table("events").unwrap();
        let latest = engine.snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&latest, "events").unwrap().unwrap();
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
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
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
    let next = Ddl::new(&instance).create_table("other", b"schema").unwrap();
    assert!(next > *new_ids.last().unwrap());

    for _ in 0..6 {
        instance.maintain(snapshot.version()).unwrap();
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
    let app = native_catalog::TableName {
        database: "app",
        table: "events",
    };
    let neighbor = native_catalog::TableName {
        database: "app_next",
        table: "events",
    };
    let (base, retired_index, neighbor_tablet) = {
        let instance = Instance::open(dir.path()).unwrap();
        Ddl::new(&instance).create_database("app").unwrap();
        Ddl::new(&instance).create_database("app_next").unwrap();
        let base = Ddl::new(&instance).create_table(app, b"schema").unwrap();
        let neighbor_tablet = Ddl::new(&instance).create_table(neighbor, b"schema").unwrap();
        insert(&instance, base, b"key", b"value", true);
        let snapshot = instance.transaction_engine().snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&snapshot, app).unwrap().unwrap();
        Ddl::new(&instance)
            .create_index(app, (table.id, table.revision), b"idx", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(snapshot);
        let snapshot = instance.transaction_engine().snapshot(None).unwrap();
        let index = Catalog::new(&instance)
            .find_table(&snapshot, app)
            .unwrap()
            .unwrap()
            .indexes[0]
            .tablet;
        instance
            .maintain(snapshot.version())
            .unwrap();
        Ddl::new(&instance).drop_database("app").unwrap();
        assert!(Catalog::new(&instance).database_exists(&snapshot, "app").unwrap());
        let old = instance.tablets().pin_read(index, &snapshot).unwrap();
        assert!(old.get_many(&[b"key"]).unwrap()[0].is_some());
        (base, index, neighbor_tablet)
    };

    let instance = Instance::open_existing(dir.path()).unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    assert!(!Catalog::new(&instance).database_exists(&snapshot, "app").unwrap());
    assert_eq!(
        Catalog::new(&instance)
            .find_table(&snapshot, neighbor)
            .unwrap()
            .unwrap()
            .tablet,
        neighbor_tablet
    );

    for _ in 0..5 {
        instance.maintain(snapshot.version()).unwrap();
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
    let tablet = Ddl::new(&primary).create_table("events", b"initial").unwrap();
    insert(&primary, tablet, b"flushed", b"baseline", true);
    let payload = vec![0x42; 1024 * 1024];
    for index in 0..18_u8 {
        insert(&primary, tablet, &[index], &payload, true);
    }
    primary
        .tablets()
        .flush_and_reclaim(
            primary.transaction_engine(),
            tablet,
            0,
            Instant::now() + Duration::from_secs(10),
        )
        .result
        .unwrap();
    assert!(primary.checkpoint().unwrap() >= wal::BLOCK_SIZE);

    let baseline = primary.capture_baseline().unwrap();
    baseline.seed(&destination, tablet_storage::TableLayout::default(), open_metadata).unwrap();
    let mut standby = Standby::open(&destination, tablet_storage::TableLayout::default(), open_metadata).unwrap();
    let base = standby.verify().unwrap();
    assert!(base.curr_lsn > wal::BLOCK_SIZE);
    assert_ne!(base.curr_lsn % wal::BLOCK_SIZE, 0);
    drop(standby);
    assert!(matches!(
        Instance::open(&destination),
        Err(storage_engine::Error::StandbyRole)
    ));
    assert!(matches!(
        baseline.seed(&destination, tablet_storage::TableLayout::default(), open_metadata),
        Err(storage_engine::Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    let empty = directory.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(matches!(
        baseline.seed(&empty, tablet_storage::TableLayout::default(), open_metadata),
        Err(storage_engine::Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(std::fs::read_dir(&empty).unwrap().count(), 0);

    insert(&primary, tablet, b"tail", b"after backup", true);
    let tail_tablet = Ddl::new(&primary).create_table("tail", b"new").unwrap();
    insert(&primary, tail_tablet, b"new", b"tail tablet", true);
    for index in 20..38_u8 {
        insert(&primary, tablet, &[index], &payload, true);
    }
    assert!(primary.checkpoint().unwrap() <= base.curr_lsn);
    let mut standby = Standby::open(&destination, tablet_storage::TableLayout::default(), open_metadata).unwrap();
    let end = baseline.catch_up(&mut standby).unwrap();
    assert!(end.curr_lsn > base.curr_lsn + wal::BLOCK_SIZE);
    assert_eq!(standby.verify().unwrap(), end);
    drop(standby);

    let mut standby = Standby::open(&destination, tablet_storage::TableLayout::default(), open_metadata).unwrap();
    assert_eq!(standby.verify().unwrap(), end);
    assert_eq!(baseline.catch_up(&mut standby).unwrap(), end);
    insert(&primary, tablet, b"resume", b"after restart", true);
    let resumed = baseline.catch_up(&mut standby).unwrap();
    assert!(resumed.curr_lsn > end.curr_lsn);
    assert_eq!(standby.verify().unwrap(), resumed);
    assert!(matches!(
        standby.switchover(&primary_path),
        Err(storage_engine::Error::Io(_))
    ));

    insert(&primary, tablet, b"before stop", b"final tail", true);
    drop(baseline);
    drop(primary);
    let standby = Standby::open(&destination, tablet_storage::TableLayout::default(), open_metadata).unwrap();
    assert!(standby.switchover(&primary_path).unwrap().curr_lsn > resumed.curr_lsn);
    assert!(matches!(
        Instance::open(&primary_path),
        Err(storage_engine::Error::DemotedRole)
    ));
    let promoted = Instance::open(&destination).unwrap();
    insert(&promoted, tablet, b"promoted", b"new primary", true);
    drop(promoted);

    let promoted = Instance::open(&destination).unwrap();
    let snapshot = promoted.transaction_engine().snapshot(None).unwrap();
    assert_eq!(
        Catalog::new(&promoted)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .tablet,
        tablet
    );
    assert_eq!(
        Catalog::new(&promoted)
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
    let tablet = Ddl::new(&instance).create_table("events", b"event schema").unwrap();
    let dropped = Ddl::new(&instance).create_table("dropped", b"old schema").unwrap();
    assert!(matches!(
        Ddl::new(&instance).create_table("events", b"duplicate"),
        Err(QueryError::Catalog(error)) if matches!(*error, native_catalog::Error::TableExists)
    ));
    insert(&instance, tablet, b"on disk", b"first", true);
    instance
        .tablets()
        .flush_and_reclaim(
            instance.transaction_engine(),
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
    let previous = instance.transaction_engine().snapshot(None).unwrap();
    assert_eq!(Ddl::new(&instance).drop_table("dropped").unwrap(), dropped);
    assert_eq!(
        Catalog::new(&instance)
            .find_table(&previous, "dropped")
            .unwrap()
            .unwrap()
            .tablet,
        dropped
    );
    Ddl::new(&instance).create_table("tail", b"new schema").unwrap();
    insert(&instance, tablet, b"in wal", b"second", true);
    insert(&instance, tablet, b"aborted", b"third", false);
    // Simulate loss of the process without running Instance::drop.
    std::process::exit(42);
}

#[test]
fn maintenance_preserves_a_retired_root_until_its_reader_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let tablet = Ddl::new(&instance).create_table("events", b"event schema").unwrap();
    insert(&instance, tablet, b"k", b"v", true);

    let pinned = instance.transaction_engine().snapshot(None).unwrap();
    let tick = |stage: &str| {
        let current = instance.transaction_engine().snapshot(None).unwrap().version();
        instance
            .maintain(current)
            .unwrap_or_else(|error| panic!("{stage}: {error:?}"));
    };
    tick("before drop");
    Ddl::new(&instance).drop_table("events").unwrap();
    for _ in 0..4 {
        tick("pinned reader");
    }
    let read = instance.tablets().pin_read(tablet, &pinned).unwrap();
    assert_eq!(
        &*read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value,
        b"v"
    );
    drop(read);
    drop(pinned);

    for _ in 0..4 {
        tick("reader released");
    }
    assert!(matches!(
        instance.tablets().pin(tablet),
        Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
    ));
    drop(instance);
    let reopened = Instance::open(dir.path()).unwrap();
    let current = reopened.transaction_engine().snapshot(None).unwrap();
    assert!(Catalog::new(&reopened).find_table(&current, "events").unwrap().is_none());
}

#[test]
fn catalog_revision_fences_old_writers_after_replay() {
    use transaction::Error as TxError;

    let dir = tempfile::tempdir().unwrap();
    let verify_stale = |instance: &Instance, old_target| {
        let engine = instance.transaction_engine();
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
        let engine = instance.transaction_engine();
        Ddl::new(&instance).create_table("events", b"old layout").unwrap();
        let old_view = engine.snapshot(None).unwrap();
        let old = Catalog::new(&instance).find_table(&old_view, "events").unwrap().unwrap();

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
            Ddl::new(&instance).revise_table("events", &old, b"new metadata", None),
            Err(QueryError::Transaction(TxError::Conflict))
        ));
        engine.commit(&active).unwrap();
        instance.checkpoint().unwrap();
        Ddl::new(&instance)
            .revise_table("events", &old, b"new metadata", None)
            .unwrap();
        let previous = Catalog::new(&instance).find_table(&old_view, "events").unwrap().unwrap();
        assert_eq!(previous.definition, b"old layout");
        assert_eq!(previous.revision, old.revision);
        assert!(matches!(
            Ddl::new(&instance).revise_table("events", &old, b"lost update", None),
            Err(QueryError::Transaction(TxError::StaleSchema))
        ));
        verify_stale(&instance, previous.write_target());
        old.write_target()
    };

    for _ in 0..2 {
        let instance = Instance::open(dir.path()).unwrap();
        verify_stale(&instance, old_target);
        let engine = instance.transaction_engine();
        let snapshot = engine.snapshot(None).unwrap();
        let current = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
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
    use std::sync::mpsc;
    use std::thread;

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let tablet = Ddl::new(&instance).create_table("events", b"schema").unwrap();
    insert(&instance, tablet, b"a", b"old", true);
    insert(&instance, tablet, b"b", b"removed", true);
    let pinned = instance.transaction_engine().snapshot(None).unwrap();
    let old = Catalog::new(&instance).find_table(&pinned, "events").unwrap().unwrap();
    // This transaction started before the source snapshot.
    let engine = instance.transaction_engine();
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
            Ddl::new(&instance).create_index(
                "events",
                (old.id, old.revision),
                b"idx",
                16,
                false,
                move |key, value| {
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
                    let mut index = value.to_vec();
                    index.extend_from_slice(key);
                    Ok(Some(index))
                },
            )
        });
        assert_eq!(
            in_backfill.recv_timeout(Duration::from_secs(5)).unwrap(),
            "base"
        );
        let now = engine.snapshot(None).unwrap();
        assert!(Catalog::new(&instance)
            .find_table(&now, "events")
            .unwrap()
            .unwrap()
            .indexes
            .is_empty());
        engine.commit(&writer).unwrap();
        insert(&instance, tablet, b"c", b"inserted", true);
        // Advancing and reclaiming physical storage must preserve the pinned
        // baseline and post-baseline versions required by reconciliation.

        instance
            .maintain(engine.snapshot(None).unwrap().version())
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
    assert!(Catalog::new(&instance)
        .find_table(&pinned, "events")
        .unwrap()
        .unwrap()
        .indexes
        .is_empty());
    drop(pinned);
    drop(instance);

    let reopened = Instance::open(dir.path()).unwrap();
    let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
    let current = Catalog::new(&reopened).find_table(&snapshot, "events").unwrap().unwrap();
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
}

#[test]
fn removing_an_index_fences_old_writes_and_reclaims_its_tablet_after_recovery() {
    let directory = tempfile::tempdir().unwrap();

    let (base, retired, old_revision) = {
        let instance = Instance::open(directory.path()).unwrap();
        let engine = instance.transaction_engine();
        let base = Ddl::new(&instance).create_table("events", b"schema").unwrap();
        insert(&instance, base, b"first", b"value", true);
        let current = engine.snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&current, "events").unwrap().unwrap();
        Ddl::new(&instance)
            .create_index("events", (table.id, table.revision), b"by_value", 2, false, |key, _| {
                Ok(Some(key.to_vec()))
            })
            .unwrap();
        drop(current);
        let pinned = engine.snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&pinned, "events").unwrap().unwrap();
        let index = table.indexes[0].tablet;
        instance.maintain(pinned.version()).unwrap();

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
            Ddl::new(&instance).drop_index("events", b"by_value"),
            Err(QueryError::Transaction(
                transaction::Error::Conflict
            ))
        ));
        engine.abort(&writer).unwrap();

        Ddl::new(&instance).drop_index("events", b"BY_VALUE").unwrap();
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
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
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
        instance.maintain(snapshot.version()).unwrap();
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
        let engine = instance.transaction_engine();
        let base = Ddl::new(&instance).create_table("events", b"schema").unwrap();
        insert(&instance, base, b"a", b"original", true);
        insert(&instance, base, b"z", b"moved", true);
        let snapshot = engine.snapshot(None).unwrap();
        let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
        let (entered, wait_for_build) = mpsc::channel();
        let (finished, wait_for_write) = mpsc::channel();

        thread::scope(|scope| {
            let build = scope.spawn(|| {
                let mut initial_paused = false;
                let mut catchup_paused = false;
                Ddl::new(&instance).create_index(
                    "events",
                    (table.id, table.revision),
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

            instance
                .maintain(engine.snapshot(None).unwrap().version())
                .unwrap();
            finished.send(()).unwrap();
            build.join().unwrap().unwrap();
        });
    }

    let instance = Instance::open(directory.path()).unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    let table = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
    let [index] = table.indexes.as_slice() else {
        panic!("expected the committed unique index");
    };
    assert!(index.unique);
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

#[test]
fn index_build_rejects_a_same_name_replacement_with_the_same_revision() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Instance::open(dir.path()).unwrap();
    let catalog = Catalog::new(&storage);
    Ddl::new(&storage).create_table("events", b"original").unwrap();
    let snapshot = storage.transaction_engine().snapshot(None).unwrap();
    let original = catalog.find_table(&snapshot, "events").unwrap().unwrap();
    Ddl::new(&storage).drop_table("events").unwrap();
    Ddl::new(&storage).create_table("events", b"replacement").unwrap();
    let latest = storage.transaction_engine().snapshot(None).unwrap();
    let replacement = catalog.find_table(&latest, "events").unwrap().unwrap();
    assert_eq!(replacement.revision, original.revision);

    let expected = (original.id, original.revision);
    assert!(matches!(
        Ddl::new(&storage).create_index("events", expected, b"idx", 2, false, |_, _| Ok(None)),
        Err(QueryError::Transaction(transaction::Error::StaleSchema))
    ));
}

#[test]
fn replacing_a_tablet_preserves_relation_identity() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let tablet = Ddl::new(&instance).create_table("events", b"schema").unwrap();
    let snapshot = instance.transaction_engine().snapshot(None).unwrap();
    let original = Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(original.tablet, tablet);
    assert_ne!(original.id.0, tablet.0);

    let replacement = Ddl::new(&instance).truncate_table("events").unwrap();
    assert_ne!(replacement, tablet);
    let current = instance.transaction_engine().snapshot(None).unwrap();
    let truncated = Catalog::new(&instance).find_table(&current, "events").unwrap().unwrap();
    assert_eq!(truncated.id, original.id);
    assert_eq!(truncated.tablet, replacement);
    assert_eq!(
        Catalog::new(&instance).find_table(&snapshot, "events").unwrap().unwrap().tablet,
        tablet,
    );

    drop(current);
    drop(snapshot);
    drop(instance);
    let reopened = Instance::open_existing(dir.path()).unwrap();
    let snapshot = reopened.transaction_engine().snapshot(None).unwrap();
    let recovered = Catalog::new(&reopened).find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(recovered.id, original.id);
    assert_eq!(recovered.tablet, replacement);
}
