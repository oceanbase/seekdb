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

mod column_changes;

use super::TxFailure;
use ::ddl::test_support as fixture;
use crate::session::tests::{database, run_in, run_ddl, Instance};
use catalog::ClusterCatalog;
use engine::{test_support, Isolation, Mutation, DatabaseStore, TabletId};
use std::path::Path;
use std::time::{Duration, Instant};

fn base_tablet(engine: &engine::DatabaseStore, catalog: catalog::DatabaseCatalog<'_>, name: &str) -> engine::TabletId {
    let snapshot = engine.snapshot(None).unwrap();
    catalog.find_table(&snapshot, name).unwrap().unwrap().tablet
}

fn schema(name: &[u8]) -> super::VersionedColumns {
    use catalog_types::column_history::{ColumnDefinition, ColumnKind};
    super::VersionedColumns::initial(vec![
        ColumnDefinition::for_create(
            16,
            name.to_vec(),
            ColumnKind::Signed(sql_types::IntegerWidth::I64),
            8,
            1,
            false,
        ),
        ColumnDefinition::for_create(
            17,
            b"payload".to_vec(),
            ColumnKind::Blob(::sql_types::LobSize::Long),
            0,
            0,
            false,
        ),
    ])
}

// These tests control raw tablet keys and transaction timing. Values still
// have to follow the physical layout published by CREATE TABLE.
fn image(payload: &[u8]) -> Vec<u8> {
    let mut row = storage_row::Encoder::with_capacity(payload.len() + 48);
    row.push(17, Some(payload)).unwrap();
    row.finish_image(0).unwrap()
}

fn payload(image: &[u8]) -> Vec<u8> {
    let layout = row_store::RowCodec::physical_layout(&schema(b"id")).unwrap();
    let mut result = None;
    layout.visit(image, storage_row::Selection::All, |id, field| {
        if id == 17 {
            result = Some(field?.to_vec());
        }
        Some(())
    }).unwrap();
    result.unwrap()
}

fn insert(instance: &DatabaseStore, tablet: TabletId, key: &[u8], value: &[u8], commit: bool) {
    let engine = instance;
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    instance.write_in_statement(&tx, &statement, tablet.into(), Mutation::insert(key, &image(value))).unwrap();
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
    let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    let table = database(&instance).find_table(&snapshot, "events").unwrap().unwrap();
    assert_eq!(table.schema().columns[0].definition.name, b"event schema");
    assert!(database(&instance).find_table(&snapshot, "dropped").unwrap().is_none());
    let tail = database(&instance).find_table(&snapshot, "tail").unwrap().unwrap();
    assert_ne!(tail.tablet, table.tablet);
    assert_eq!(tail.schema().columns[0].definition.name, b"new schema");
    assert!(instance.validate_tablet(tail.tablet).is_ok());
    let read = instance
        .read(table.tablet, &snapshot, None)
        .unwrap();
    let rows = read
        .get_many(&[b"on disk", b"in wal", b"aborted", &[17]])
        .unwrap();
    assert_eq!(payload(&rows[0].as_ref().unwrap().value), b"first");
    assert_eq!(payload(&rows[1].as_ref().unwrap().value), b"second");
    assert!(rows[2].is_none());
    assert_eq!(payload(&rows[3].as_ref().unwrap().value), vec![0x42; 1024 * 1024]);
}

#[test]
fn startup_requires_tablet_roots_to_match_installed_wal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let instance = Instance::open(path).unwrap().main.engine().clone();
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    insert(&instance, tablet, b"old", b"before checkpoint", true);
    instance.checkpoint().unwrap();
    let (old_scn, old_lsn) = test_support::wal_position(&instance);
    drop(instance);

    let wal = path.join("wal");
    let old_wal = path.join("old-wal");
    std::fs::create_dir(&old_wal).unwrap();
    for entry in std::fs::read_dir(&wal).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), old_wal.join(entry.file_name())).unwrap();
    }

    let instance = Instance::open_existing(path).unwrap().main.engine().clone();
    insert(&instance, tablet, b"new", b"after checkpoint", true);
    test_support::flush(&instance, tablet, None);
    let current_position = test_support::wal_position(&instance);
    let invalid_positions = [
        ("wrong-scn", current_position.1),
        ("inside-record", old_lsn - 1),
    ];
    for (name, lsn) in invalid_positions {
        let dest = path.join(name);
        let metadata = kv_api::Store::new(kv::KVStore::open(dest.join("kv")).unwrap());
        test_support::copy_roots(&instance, &dest, metadata, |id| {
            if id == tablet { (old_scn, lsn) } else { current_position }
        });
    }
    // The physical root is durable, but the transaction checkpoint is still the first one.
    drop(instance);
    let current_wal = path.join("current-wal");
    std::fs::rename(&wal, &current_wal).unwrap();
    std::fs::rename(old_wal, &wal).unwrap();
    assert!(
        matches!(
            Instance::open_existing(path),
            Err(engine::Error::TabletWalMismatch(root)) if root.tablet == tablet
        ),
        "startup admitted a root from beyond WAL end"
    );

    std::fs::rename(&wal, path.join("rejected-wal")).unwrap();
    std::fs::rename(current_wal, &wal).unwrap();
    let move_tablets = |from: &Path, to: &Path| {
        std::fs::create_dir_all(to).unwrap();
        for file in ["kv", "sstables"] {
            std::fs::rename(from.join(file), to.join(file)).unwrap();
        }
    };
    let current_tablets = path.join("current-tablets");
    move_tablets(path, &current_tablets);
    for (name, lsn) in invalid_positions {
        let invalid = path.join(name);
        move_tablets(&invalid, path);
        assert!(
            matches!(
                Instance::open_existing(path),
                Err(engine::Error::TabletWalMismatch(root))
                    if root.tablet == tablet && root.replay_lsn == lsn
            ),
            "startup accepted {name} at LSN {lsn}"
        );
        move_tablets(path, &invalid);
    }
    move_tablets(&current_tablets, path);

    let instance = Instance::open_existing(path).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    let reader = instance.read(tablet, &snapshot, None).unwrap();
    let rows = reader.get_many(&[b"old", b"new"]).unwrap();
    assert_eq!(payload(&rows[0].as_ref().unwrap().value), b"before checkpoint");
    assert_eq!(payload(&rows[1].as_ref().unwrap().value), b"after checkpoint");
}

#[test]
fn first_access_rejects_missing_live_table_and_index_roots() {
    for remove_index in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"event schema"))).unwrap();
        let base = base_tablet(&instance, database(&instance), "events");
        let snapshot = instance.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        run_ddl(&instance, |ddl| {
            ddl.create_index_with(
                "events",
                table.version(),
                b"idx",
                17,
                fixture::IndexKind::Ordinary, false,
                |key, _| Ok(Some((key.to_vec(), None))),
            )
        })
        .unwrap();
        drop(snapshot);
        let snapshot = instance.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        let missing = if remove_index {
            table.indexes[0].tablet
        } else {
            base
        };
        drop(snapshot);

        // Removing only empty local state must preserve a live logical
        // registration. Neither the table nor its index has flushed rows.
        instance.checkpoint().unwrap();
        test_support::remove_empty_root(&instance, missing);
        drop(instance);
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        let snapshot = instance.snapshot(None).unwrap();
        assert!(instance.read(missing, &snapshot, None).is_ok());
        drop(snapshot);

        // Deliberately leave the SQL catalog pointing at a missing logical
        // registration. Reopening must not fabricate one from the catalog.
        let tx = instance.begin(Isolation::ReadCommitted, false).unwrap();
        instance.stage_retire_tablets(&tx, &[missing]).unwrap();
        instance.commit(&tx).unwrap();
        test_support::advance_history_floor(&instance, instance.snapshot(None).unwrap().version());
        instance.checkpoint().unwrap();
        test_support::reclaim_retired(&instance);
        assert!(!test_support::retirement_pending(&instance));
        instance.checkpoint().unwrap();
        drop(instance);
        let reopened = Instance::open(dir.path()).unwrap().main.engine().clone();
        let snapshot = reopened.snapshot(None).unwrap();
        let table = database(&reopened)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        let (healthy, damaged) = if remove_index {
            (base, table.indexes[0].tablet)
        } else {
            (table.indexes[0].tablet, base)
        };
        assert!(reopened.read(healthy, &snapshot, None).is_ok());
        assert!(matches!(
            reopened.read(damaged, &snapshot, None),
            Err(engine::TabletError::UnregisteredTablet(id)) if id == missing
        ));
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

    let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"event schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    drop(instance);
    let instance = Instance::open_existing(dir.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    assert_eq!(
        database(&instance)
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
    assert!(!directory.path().join("kv").exists());
}

#[test]
fn truncating_a_table_replaces_all_roots_and_keeps_older_reads() {
    let dir = tempfile::tempdir().unwrap();
    let (new_ids, old_ids) = {
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        let engine = instance.as_ref();
        run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
        let old_base = base_tablet(&instance, database(&instance), "events");
        insert(&instance, old_base, b"key", b"value", true);
        for name in [b"one".as_slice(), b"two".as_slice()] {
            let read = engine.snapshot(None).unwrap();
            let table = database(&instance)
                .find_table(&read, "events")
                .unwrap()
                .unwrap();
            run_ddl(&instance, |ddl| {
                ddl.create_index_with(
                    "events",
                    table.version(),
                    name,
                    17,
                    fixture::IndexKind::Unique, false,
                    |key, _| Ok(Some((key.to_vec(), None))),
                )
            })
            .unwrap();
        }
        let old = engine.snapshot(None).unwrap();
        let previous = database(&instance)
            .find_table(&old, "events")
            .unwrap()
            .unwrap();
        let old_ids: Vec<_> = std::iter::once(old_base)
            .chain(previous.indexes.iter().map(|index| index.tablet))
            .collect();

        instance.maintain(old.version()).unwrap();

        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        test_support::write_statement_batch(
            engine, &writer,
                &statement,
                previous.write_target(),
                &[Mutation::put(b"active", &image(b"pending"))],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        assert!(matches!(
            run_ddl(&instance, |ddl| fixture::truncate_table(&ddl, "events")),
            Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))
        ));
        engine.abort(&writer).unwrap();

        run_ddl(&instance, |ddl| fixture::truncate_table(&ddl, "events")).unwrap();
        let new_base = base_tablet(&instance, database(&instance), "events");
        let latest = engine.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&latest, "events")
            .unwrap()
            .unwrap();
        assert_eq!(table.tablet, new_base);
        assert_eq!(
            table.schema().columns[0].definition.name,
            previous.schema().columns[0].definition.name
        );
        assert!(table.revision > previous.revision);
        assert_eq!(table.indexes.len(), 2);
        let new_ids: Vec<_> = std::iter::once(new_base)
            .chain(table.indexes.iter().map(|index| index.tablet))
            .collect();
        assert!(new_ids.windows(2).all(|pair| pair[0] < pair[1]));
        for id in &new_ids {
            assert!(!old_ids.contains(id));
            let read = instance.read(*id, &latest, None).unwrap();
            assert!(read.get_many(&[b"key"]).unwrap()[0].is_none());
        }
        for id in &old_ids {
            let read = instance.read(*id, &old, None).unwrap();
            assert!(read.get_many(&[b"key"]).unwrap()[0].is_some());
        }
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        assert_eq!(
            test_support::write_statement_batch(
                engine, &writer,
                &statement,
                previous.write_target(),
                &[Mutation::put(b"key", &image(b"stale"))],
            ),
            Err(engine::TransactionError::Outcome(TxFailure::StaleWrite))
        );
        engine.end_statement(&writer, &statement, true).unwrap();
        engine.abort(&writer).unwrap();
        insert(&instance, new_base, b"key", b"replacement", true);
        (new_ids, old_ids)
    };

    let instance = Instance::open_existing(dir.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    let table = database(&instance)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    assert_eq!(table.tablet, new_ids[0]);
    assert_eq!([table.indexes[0].tablet, table.indexes[1].tablet], new_ids[1..]);
    let read = instance.read(table.tablet, &snapshot, None).unwrap();
    assert_eq!(
        payload(&read.get_many(&[b"key"]).unwrap()[0].as_ref().unwrap().value),
        b"replacement"
    );
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "other", &schema(b"schema"))).unwrap();
    let next = base_tablet(&instance, database(&instance), "other");
    assert!(next > *new_ids.last().unwrap());

    for _ in 0..6 {
        instance.maintain(snapshot.version()).unwrap();
    }
    for retired in old_ids {
        assert!(matches!(
            instance.validate_tablet(retired),
            Err(engine::TabletError::UnregisteredTablet(id)) if id == retired
        ));
    }
}

#[test]
fn dropping_a_database_reclaims_its_table_and_index_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (base, retired_index, neighbor_tablet) = {
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        run_ddl(&instance, |ddl| fixture::create_database(&ddl, "app")).unwrap();
        run_ddl(&instance, |ddl| fixture::create_database(&ddl, "app_next")).unwrap();
        let cluster = ClusterCatalog;
        let view = instance.snapshot(None).unwrap();
        let app = cluster.database(&view, "app").unwrap();
        let neighbor = cluster.database(&view, "app_next").unwrap();
        run_in(&instance, app, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
        run_in(&instance, neighbor, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
        let base = base_tablet(&instance, app, "events");
        let neighbor_tablet = base_tablet(&instance, neighbor, "events");
        drop(view);
        insert(&instance, base, b"key", b"value", true);
        let snapshot = instance.snapshot(None).unwrap();
        let table = app.find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        run_in(&instance, app, |ddl| {
            ddl.create_index_with(
                "events",
                table.version(),
                b"idx",
                17,
                fixture::IndexKind::Ordinary, false,
                |key, _| Ok(Some((key.to_vec(), None))),
            )
        })
        .unwrap();
        drop(snapshot);
        let snapshot = instance.snapshot(None).unwrap();
        let index = app.find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .indexes[0]
            .tablet;
        instance.maintain(snapshot.version()).unwrap();
        run_ddl(&instance, |ddl| fixture::drop_database(&ddl, "app")).unwrap();
        assert!(ClusterCatalog.database_exists(&snapshot, "app").unwrap());
        let old = instance.read(index, &snapshot, None).unwrap();
        assert!(old.get_many(&[b"key"]).unwrap()[0].is_some());
        (base, index, neighbor_tablet)
    };

    let instance = Instance::open_existing(dir.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    assert!(!ClusterCatalog.database_exists(&snapshot, "app").unwrap());
    assert_eq!(
        ClusterCatalog.database(&snapshot,"app_next").unwrap()
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .tablet,
        neighbor_tablet
    );

    // Maintenance visits one retired root per pass. The database owns
    // local catalog and index roots in addition to these two data roots.
    for _ in 0..128 {
        instance.maintain(snapshot.version()).unwrap();
        if [base, retired_index]
            .iter()
            .all(|id| instance.validate_tablet(*id).is_err())
        {
            break;
        }
    }
    for retired in [base, retired_index] {
        assert!(matches!(
            instance.validate_tablet(retired),
            Err(engine::TabletError::UnregisteredTablet(id)) if id == retired
        ));
    }
}

#[test]
fn write_before_exit() {
    let Some(dir) = std::env::var_os("SEEKDB_TEST_RUNTIME_DIRECTORY") else {
        return;
    };
    let instance = Instance::open(std::path::Path::new(&dir))
        .unwrap()
        .main
        .engine()
        .clone();
    assert!(Instance::open(std::path::Path::new(&dir)).is_err());
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"event schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "dropped", &schema(b"old schema"))).unwrap();
    let dropped = base_tablet(&instance, database(&instance), "dropped");
    assert!(matches!(
        run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"duplicate"))),
        Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::TableExists))
    ));
    insert(&instance, tablet, b"on disk", b"first", true);
    test_support::flush_and_reclaim(&instance, tablet, Instant::now() + Duration::from_secs(5));
    let payload = vec![0x42; 1024 * 1024];
    for index in 0..18_u8 {
        insert(&instance, tablet, &[index], &payload, true);
    }
    assert!(instance.checkpoint().unwrap() >= wal::BLOCK_SIZE);
    let previous = instance.snapshot(None).unwrap();
    run_ddl(&instance, |ddl| fixture::drop_table(&ddl, "dropped")).unwrap();
    assert_eq!(
        database(&instance)
            .find_table(&previous, "dropped")
            .unwrap()
            .unwrap()
            .tablet,
        dropped
    );
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "tail", &schema(b"new schema"))).unwrap();
    insert(&instance, tablet, b"in wal", b"second", true);
    insert(&instance, tablet, b"aborted", b"third", false);
    // Simulate loss of the process without running Instance::drop.
    std::process::exit(42);
}

#[test]
fn maintenance_preserves_a_retired_root_until_its_reader_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"event schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    insert(&instance, tablet, b"k", b"v", true);

    let pinned = instance.snapshot(None).unwrap();
    let tick = |stage: &str| {
        let current = instance.snapshot(None).unwrap().version();
        instance
            .maintain(current)
            .unwrap_or_else(|error| panic!("{stage}: {error:?}"));
    };
    tick("before drop");
    run_ddl(&instance, |ddl| fixture::drop_table(&ddl, "events")).unwrap();
    for _ in 0..4 {
        tick("pinned reader");
    }
    let read = instance.read(tablet, &pinned, None).unwrap();
    assert_eq!(
        payload(&read.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value),
        b"v"
    );
    drop(read);
    drop(pinned);

    for _ in 0..4 {
        tick("reader released");
    }
    assert!(matches!(
        instance.validate_tablet(tablet),
        Err(engine::TabletError::UnregisteredTablet(id)) if id == tablet
    ));
    drop(instance);
    let reopened = Instance::open(dir.path()).unwrap().main.engine().clone();
    let current = reopened.snapshot(None).unwrap();
    assert!(database(&reopened)
        .find_table(&current, "events")
        .unwrap()
        .is_none());
}

#[test]
fn catalog_revision_fences_old_writers_after_replay() {
    use engine::TransactionError as TxError;

    let dir = tempfile::tempdir().unwrap();
    let verify_stale = |instance: &DatabaseStore, old_target| {
        let engine = instance;
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        let error = test_support::write_statement_batch(
            engine, &tx,
                &statement,
                old_target,
                &[Mutation::put(b"stale", &image(b"should not publish"))],
            )
            .unwrap_err();
        assert_eq!(error, TxError::Outcome(TxFailure::StaleSchema));
        engine.end_statement(&tx, &statement, true).unwrap();
        engine.abort(&tx).unwrap();
    };
    let old_target = {
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        let engine = instance.as_ref();
        run_ddl(&instance, |ddl| {
            fixture::create_table(&ddl, "events", &schema(b"old layout"))
        })
        .unwrap();
        let old_view = engine.snapshot(None).unwrap();
        let old = database(&instance)
            .find_table(&old_view, "events")
            .unwrap()
            .unwrap();

        let active = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&active).unwrap();
        test_support::write_statement_batch(
            engine, &active,
                &statement,
                old.write_target(),
                &[Mutation::put(b"k", &image(b"v"))],
            )
            .unwrap();
        engine.end_statement(&active, &statement, false).unwrap();
        assert!(matches!(
            run_ddl(&instance, |ddl| fixture::rename_column(&ddl, "events", old.version(), "old layout", "new metadata")),
            Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))
        ));
        engine.commit(&active).unwrap();
        instance.checkpoint().unwrap();
        run_ddl(&instance, |ddl| {
            fixture::rename_column(&ddl, "events", old.version(), "old layout", "new metadata")
        })
        .unwrap();
        let previous = database(&instance)
            .find_table(&old_view, "events")
            .unwrap()
            .unwrap();
        assert_eq!(
            previous.schema().columns[0].definition.name,
            b"old layout"
        );
        assert_eq!(previous.revision, old.revision);
        assert!(matches!(
            run_ddl(&instance, |ddl| fixture::rename_column(&ddl, "events", old.version(), "old layout", "lost update")),
            Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::StaleSchema))
        ));
        verify_stale(&instance, previous.write_target());
        old.write_target()
    };

    for _ in 0..2 {
        let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
        verify_stale(&instance, old_target);
        let engine = instance.as_ref();
        let snapshot = engine.snapshot(None).unwrap();
        let current = database(&instance)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        assert_eq!(
            current.schema().columns[0].definition.name,
            b"new metadata"
        );
        assert!(Some(current.revision) > old_target.schema_version);
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        test_support::write_statement_batch(
            engine, &tx,
                &statement,
                current.write_target(),
                &[Mutation::put(b"k", &image(b"updated"))],
            )
            .unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap();
        instance.checkpoint().unwrap();
    }
}

#[test]
fn relation_pages_track_persisted_bytes_after_maintenance() {
    use crate::session::{tests::query, Session};
    use variables::instance::Config;

    let dir = tempfile::tempdir().unwrap();
    let store = Instance::open(dir.path()).unwrap().main;
    let path = dir.path().join("etc/test.conf");
    let config = std::sync::Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(store.clone(), config, || false, 1);
    let mut run = |sql| query(&mut session, sql).unwrap();
    run("CREATE TABLE measured(id int, payload text)");
    run("INSERT INTO measured SELECT i, md5(i::text) FROM generate_series(1,2048) AS g(i)");
    let stats = "SELECT relpages, pg_relation_size(oid) FROM pg_class WHERE relname='measured'";
    run("ANALYZE measured");
    let before = run(stats);
    assert_eq!(before[0][0].as_i64().unwrap(), Some(0));
    assert_eq!(before[0][1].as_i64().unwrap(), Some(0));

    store.checkpoint().unwrap();
    let persisted = run(stats);
    let blocks = persisted[0][1].as_i64().unwrap().unwrap() / 8192;
    assert!(blocks > 0);
    assert_eq!(persisted[0][0].as_i64().unwrap(), Some(0));
    for command in ["ANALYZE measured", "VACUUM measured"] {
        run("UPDATE pg_class SET relpages = 0 WHERE relname='measured'");
        run(command);
        assert_eq!(run(stats)[0][0].as_i64().unwrap(), Some(blocks), "{command}");
    }
}

#[test]
fn index_projection_blocks_writers_but_allows_readers_until_commit() {
    use crate::session::{tests::query, Session};
    use values::ScalarValue;
    use variables::instance::Config;

    let dir = tempfile::tempdir().unwrap();
    let store = Instance::open(dir.path()).unwrap().main;
    let path = dir.path().join("etc/test.conf");
    let config = std::sync::Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut other = Session::new(store.clone(), config, || false, 1);
    query(&mut other, "CREATE TABLE events(id INT PRIMARY KEY, v INT)").unwrap();
    query(&mut other, "INSERT INTO events VALUES (1, 7)").unwrap();
    query(&mut other, "SET lock_timeout='20ms'").unwrap();
    let engine = store.engine();
    let before = engine.snapshot(None).unwrap();
    let table = store
        .cache
        .open(database(engine), &before, "events".into())
        .unwrap()
        .unwrap();
    let column = table.codec().index_column(b"v").unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writes = [
        "INSERT INTO events VALUES (2, 8)",
        "UPDATE events SET v=9 WHERE id=1",
        "DELETE FROM events WHERE id=1",
    ];
    let mut projected = 0;
    fixture::in_transaction(database(engine), engine.catalog_transaction(&tx))
        .create_index_with(
            "events",
            table.version(),
            b"by_v",
            column,
            fixture::IndexKind::Ordinary, false,
            |key, row| {
                projected += 1;
                assert_eq!(
                    query(&mut other, "SELECT v FROM events").unwrap(),
                    [vec![ScalarValue::integer(7)]]
                );
                for sql in writes {
                    assert!(
                        matches!(
                            query(&mut other, sql),
                            Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))
                        ),
                        "{sql}"
                    );
                }
                Ok(table.codec().backfill_entry(column, false, key, row)?.map(|row| (row.key, row.value)))
            },
        )
        .unwrap();
    assert_eq!(projected, 1);
    assert!(matches!(
        query(&mut other, writes[0]),
        Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))
    ));
    engine.commit(&tx).unwrap();
    assert_eq!(
        query(&mut other, "SELECT id FROM events WHERE v=7").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    for sql in writes {
        query(&mut other, sql).unwrap();
    }
    assert!(query(&mut other, "SELECT id FROM events WHERE v=7")
        .unwrap()
        .is_empty());
    assert_eq!(
        query(&mut other, "SELECT id FROM events WHERE v=8").unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
}

#[test]
fn backfill_sees_private_inserts_updates_and_deletes_and_recovers_them() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    insert(&instance, tablet, b"a", b"old", true);
    insert(&instance, tablet, b"b", b"removed", true);
    let pinned = instance.snapshot(None).unwrap();
    let old = database(&instance)
        .find_table(&pinned, "events")
        .unwrap()
        .unwrap();
    let writer = instance.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = instance.begin_statement(&writer).unwrap();
    test_support::write_statement_batch(
        &instance, &writer,
            &statement,
            old.write_target(),
            &[
                Mutation::update(b"a", &image(b"changed"), &image(b"old")),
                Mutation::delete_row(b"b", Some(b"b"), &image(b"removed")),
                Mutation::insert(b"c", &image(b"inserted")),
                Mutation::insert(b"d", &image(b"last")),
            ],
        )
        .unwrap();
    instance.end_statement(&writer, &statement, false).unwrap();
    fixture::in_transaction(database(&instance), instance.catalog_transaction(&writer))
        .create_index_with(
            "events",
            old.version(),
            b"idx",
            17,
            fixture::IndexKind::Ordinary, false,
            |key, value| {
                let mut index = payload(value);
                index.extend_from_slice(key);
                Ok(Some((index, None)))
            },
        )
        .unwrap();
    let now = instance.snapshot(None).unwrap();
    assert!(database(&instance)
        .find_table(&now, "events")
        .unwrap()
        .unwrap()
        .indexes
        .is_empty());
    instance.maintain(now.version()).unwrap();
    drop(now);
    instance.commit(&writer).unwrap();
    drop(writer);
    assert!(database(&instance)
        .find_table(&pinned, "events")
        .unwrap()
        .unwrap()
        .indexes
        .is_empty());
    drop(pinned);
    drop(instance);

    let reopened = Instance::open(dir.path()).unwrap().main.engine().clone();
    let snapshot = reopened.snapshot(None).unwrap();
    let current = database(&reopened)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    let index = &current.indexes[0];
    let read = reopened.read(index.tablet, &snapshot, None).unwrap();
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
        let instance = Instance::open(directory.path()).unwrap().main.engine().clone();
        let engine = instance.as_ref();
        run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
        let base = base_tablet(&instance, database(&instance), "events");
        insert(&instance, base, b"first", b"value", true);
        let current = engine.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&current, "events")
            .unwrap()
            .unwrap();
        run_ddl(&instance, |ddl| {
            ddl.create_index_with(
                "events",
                table.version(),
                b"by_value",
                17,
                fixture::IndexKind::Ordinary, false,
                |key, _| Ok(Some((key.to_vec(), None))),
            )
        })
        .unwrap();
        drop(current);
        let pinned = engine.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&pinned, "events")
            .unwrap()
            .unwrap();
        let index = table.indexes[0].tablet;
        instance.maintain(pinned.version()).unwrap();

        let drop_index = |sql: &[u8]| {
            let parsed = parser::parse(
                sql,
                crate::statement::postgres_mode(Default::default()),
                parser::ParseMode::Sql,
                parser::StackBounds { low: 0, high: usize::MAX },
            ).unwrap_or_else(|error| panic!("{}", error.diagnostic.detail));
            let command = fixture::DropRelations::parse(parsed.root()).unwrap().expect("DROP INDEX");
            run_ddl(&instance, |ddl| command.execute(&ddl, |_| panic!("unexpected notice")))
        };

        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        test_support::write_statement_batch(
            engine, &writer,
                &statement,
                table.write_target(),
                &[Mutation::put(b"second", &image(b"uncommitted"))],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        assert!(matches!(
            drop_index(b"DROP INDEX public.by_value"),
            Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::Conflict))
        ));
        engine.abort(&writer).unwrap();

        // Quoted identifiers retain their case.
        assert!(matches!(
            drop_index(br#"DROP INDEX public."BY_VALUE""#),
            Err(error) if error.downcast_ref::<sql_error::Diagnostic>().is_some_and(|d| d.state == sql_error::SqlState::UNDEFINED_OBJECT)
        ));
        drop_index(b"DROP INDEX public.by_value").unwrap();
        let old_index = instance.read(index, &pinned, None).unwrap();
        assert!(old_index.get_many(&[b"first"]).unwrap()[0].is_some());
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        assert_eq!(
            test_support::write_statement_batch(
                engine, &writer,
                &statement,
                table.write_target(),
                &[Mutation::put(b"stale", &image(b"stale"))],
            ),
            Err(engine::TransactionError::Outcome(TxFailure::StaleSchema))
        );
        engine.end_statement(&writer, &statement, true).unwrap();
        engine.abort(&writer).unwrap();
        (base, index, table.revision)
    };

    let instance = Instance::open(directory.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    let table = database(&instance)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    assert_eq!(table.tablet, base);
    assert!(table.indexes.is_empty());
    assert!(table.revision > old_revision);
    assert!(instance
        .read(base, &snapshot, None)
        .unwrap()
        .get_many(&[b"first"])
        .unwrap()[0]
        .is_some());
    for _ in 0..4 {
        instance.maintain(snapshot.version()).unwrap();
    }
    assert!(matches!(
        instance.validate_tablet(retired),
        Err(engine::TabletError::UnregisteredTablet(id)) if id == retired
    ));
}

#[test]
fn unique_backfill_observes_key_transfers_before_build() {
    let directory = tempfile::tempdir().unwrap();
    {
        let instance = Instance::open(directory.path()).unwrap().main.engine().clone();
        let engine = instance.as_ref();
        run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
        let base = base_tablet(&instance, database(&instance), "events");
        insert(&instance, base, b"a", b"original", true);
        insert(&instance, base, b"z", b"moved", true);
        let snapshot = engine.snapshot(None).unwrap();
        let table = database(&instance)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap();
        let tx = instance.begin(Isolation::ReadCommitted, false).unwrap();
        for changes in [
            vec![
                Mutation::update(b"a", &image(b"moved"), &image(b"original")),
                Mutation::update(b"z", &image(b"other"), &image(b"moved")),
            ],
            vec![
                Mutation::update(b"a", &image(b"late"), &image(b"moved")),
                Mutation::put(b"b", &image(b"other")),
                Mutation::update(b"z", &image(b"moved"), &image(b"other")),
            ],
        ] {
            let statement = engine.begin_statement(&tx).unwrap();
            test_support::write_statement_batch(engine, &tx, &statement, table.write_target(), &changes)
                .unwrap();
            engine.end_statement(&tx, &statement, false).unwrap();
        }
        fixture::in_transaction(database(&instance), instance.catalog_transaction(&tx))
            .create_index_with(
                "events",
                table.version(),
                b"unique_value",
                17,
                fixture::IndexKind::Unique, false,
                |_, value| Ok(Some((payload(value), None))),
            )
            .unwrap();
        instance.commit(&tx).unwrap();
    }

    let instance = Instance::open(directory.path()).unwrap().main.engine().clone();
    let snapshot = instance.snapshot(None).unwrap();
    let table = database(&instance)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    let [index] = table.indexes.as_slice() else {
        panic!("expected the committed unique index");
    };
    assert!(index.unique);
    let read = instance.read(index.tablet, &snapshot, None).unwrap();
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
    let storage = Instance::open(dir.path()).unwrap().main.engine().clone();
    let catalog = database(&storage);
    run_ddl(&storage, |ddl| fixture::create_table(&ddl, "events", &schema(b"original"))).unwrap();
    let snapshot = storage.snapshot(None).unwrap();
    let original = catalog.find_table(&snapshot, "events").unwrap().unwrap();
    run_ddl(&storage, |ddl| fixture::drop_table(&ddl, "events")).unwrap();
    run_ddl(&storage, |ddl| {
        fixture::create_table(&ddl, "events", &schema(b"replacement"))
    })
    .unwrap();
    let latest = storage.snapshot(None).unwrap();
    let replacement = catalog.find_table(&latest, "events").unwrap().unwrap();
    assert_eq!(replacement.revision, original.revision);

    let expected = original.version();
    assert!(matches!(
        run_ddl(&storage, |ddl| ddl.create_index_with(
            "events",
            expected,
            b"idx",
            2,
            fixture::IndexKind::Ordinary, false,
            |_, _| Ok(None)
        )),
        Err(ref error) if matches!(engine::transaction_failure(error), Some(TxFailure::StaleSchema))
    ));
}

#[test]
fn replacing_a_tablet_preserves_relation_identity() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap().main.engine().clone();
    run_ddl(&instance, |ddl| fixture::create_table(&ddl, "events", &schema(b"schema"))).unwrap();
    let tablet = base_tablet(&instance, database(&instance), "events");
    let snapshot = instance.snapshot(None).unwrap();
    let original = database(&instance)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    assert_eq!(original.tablet, tablet);
    assert_ne!(u64::from(original.oid.0), tablet.0);

    run_ddl(&instance, |ddl| fixture::truncate_table(&ddl, "events")).unwrap();
    let replacement = base_tablet(&instance, database(&instance), "events");
    assert_ne!(replacement, tablet);
    let current = instance.snapshot(None).unwrap();
    let truncated = database(&instance)
        .find_table(&current, "events")
        .unwrap()
        .unwrap();
    assert_eq!(truncated.oid, original.oid);
    assert_eq!(truncated.tablet, replacement);
    assert_eq!(
        database(&instance)
            .find_table(&snapshot, "events")
            .unwrap()
            .unwrap()
            .tablet,
        tablet,
    );

    drop(current);
    drop(snapshot);
    drop(instance);
    let reopened = Instance::open_existing(dir.path()).unwrap().main.engine().clone();
    let snapshot = reopened.snapshot(None).unwrap();
    let recovered = database(&reopened)
        .find_table(&snapshot, "events")
        .unwrap()
        .unwrap();
    assert_eq!(recovered.oid, original.oid);
    assert_eq!(recovered.tablet, replacement);
}

#[test]
fn cached_lookups_match_cold_snapshots_across_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let store = Instance::open(dir.path()).unwrap().main;
    let engine = store.engine();
    let snapshot = || engine.snapshot(None).unwrap();
    let lookup = |view: &engine::Snapshot, name: &str| {
        let cached = store.cache.open(database(engine), view, name.into()).unwrap();
        let cold = database(engine).find_table(view, name).unwrap();
        assert_eq!(
            cached.map(|table| (table.version(), table.leaf().unwrap().base.tablet)),
            cold.as_ref().map(|t| (t.version(), t.tablet)),
        );
        cold
    };
    let before = snapshot();
    assert!(lookup(&before, "a").is_none());
    run_ddl(engine, |ddl| fixture::create_table(&ddl, "a", &schema(b"id"))).unwrap();
    let created = snapshot();
    let first = lookup(&created, "a").unwrap();
    assert!(lookup(&created, "b").is_none());
    run_ddl(engine, |ddl| fixture::rename_table(&ddl, "a", "b")).unwrap();
    assert!(lookup(&snapshot(), "a").is_none());
    assert_eq!(lookup(&snapshot(), "b").unwrap().oid, first.oid);
    run_ddl(engine, |ddl| fixture::truncate_table(&ddl, "b")).unwrap();
    assert_ne!(lookup(&snapshot(), "b").unwrap().tablet, first.tablet);
    run_ddl(engine, |ddl| fixture::drop_table(&ddl, "b")).unwrap();
    run_ddl(engine, |ddl| fixture::create_table(&ddl, "a", &schema(b"changed"))).unwrap();
    let new = lookup(&snapshot(), "a").unwrap();
    assert_ne!(first.oid, new.oid);
    assert!(lookup(&before, "a").is_none());
    assert_eq!(lookup(&created, "a").unwrap().oid, first.oid);
    assert_eq!(lookup(&snapshot(), "a").unwrap().oid, new.oid);
}

#[test]
fn scoped_allocator_keeps_its_last_range_across_restart() {
    use std::num::NonZeroU64;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = Instance::open(dir.path()).unwrap();
        let engine = store.main.engine();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let snapshot = engine.catalog_snapshot(&tx).unwrap();
        let catalog = database(engine);
        use catalog_storage::Edit;
        let transaction = engine.catalog_transaction(&tx);
        let last = (1u64 << 32) - u64::from(catalog::Oid::FIRST_USER.0);
        let reserved = transaction.reserve_oids(
            catalog.database_oid().0, NonZeroU64::new(last - 1).unwrap(), last + 1,
        ).unwrap();
        assert_eq!(reserved, Some(1..last));
        let edit = catalog.edit(&transaction, &snapshot);
        assert!(matches!(edit.new_tablets(2), Err(catalog::Error::IdExhausted)));
        engine.abort(&tx).unwrap();
    }
    for last in [true, false] {
        let store = Instance::open(dir.path()).unwrap();
        let engine = store.main.engine();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let snapshot = engine.catalog_snapshot(&tx).unwrap();
        let result = database(engine).edit(&engine.catalog_transaction(&tx), &snapshot).new_tablets(1);
        if last {
            assert_eq!(result.unwrap(), [TabletId((5u64 << 32) | u64::from(u32::MAX))]);
        } else {
            assert!(matches!(result, Err(catalog::Error::IdExhausted)));
        }
        engine.abort(&tx).unwrap();
    }
}

#[test]
fn independent_index_builds_reach_backfill_before_either_commits() {
    use crate::session::{tests::query, Session};
    use std::sync::{mpsc, Arc};
    use variables::instance::Config;

    let dir = tempfile::tempdir().unwrap();
    let store = Instance::open(dir.path()).unwrap().main;
    let path = dir.path().join("etc/index-race.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut session = Session::new(store.clone(), config, || false, 1);
    let engine = store.engine();
    let names = ["east", "west"];
    for name in names {
        query(&mut session, &format!("CREATE TABLE {name}(id INT PRIMARY KEY, v INT)")).unwrap();
        query(&mut session, &format!("INSERT INTO {name} VALUES(1,7)")).unwrap();
    }
    std::thread::scope(|scope| {
        let (ready, wait) = mpsc::channel();
        let mut release = Vec::new();
        for name in names {
            let (resume, paused) = mpsc::channel();
            release.push(resume);
            let ready = ready.clone();
            let table = store.cache.open(database(engine), &engine.snapshot(None).unwrap(), name.into())
                .unwrap().unwrap();
            scope.spawn(move || {
                let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                let column = table.codec().index_column(b"v").unwrap();
                fixture::in_transaction(database(engine), engine.catalog_transaction(&tx)).create_index_with(
                    name, table.version(), format!("{name}_v").as_bytes(), column,
                    fixture::IndexKind::Ordinary, false,
                    |key, row| {
                        ready.send(name).unwrap();
                        paused.recv_timeout(Duration::from_secs(10)).unwrap();
                        Ok(table.codec().backfill_entry(column, false, key, row)?.map(|row| (row.key, row.value)))
                    },
                ).unwrap();
                engine.commit(&tx).unwrap();
            });
        }
        let mut arrived = names.map(|_| wait.recv_timeout(Duration::from_secs(5)).unwrap());
        arrived.sort_unstable();
        assert_eq!(arrived, names);
        for signal in release {
            signal.send(()).unwrap();
        }
    });
    for name in names {
        let table = store.cache.open(database(engine), &engine.snapshot(None).unwrap(), name.into())
            .unwrap().unwrap();
        assert_eq!(table.indexes().len(), 1);
        assert_eq!(query(&mut session, &format!("SELECT id FROM {name} WHERE v=7")).unwrap(),
            [vec![values::ScalarValue::integer(1)]]);
    }
    ClusterCatalog.validate_storage_references(engine.as_ref()).unwrap();
}

#[test]
fn concurrent_index_reconciles_committed_keys_and_rejects_late_duplicates() {
    use crate::session::{tests::query, Session};
    use std::sync::Arc;
    use variables::instance::Config;

    let dir = tempfile::tempdir().unwrap();
    let store = Instance::open(dir.path()).unwrap().main;
    let path = dir.path().join("etc/concurrent-index.conf");
    let config = Arc::new(Config::open(&path, Default::default()).unwrap());
    let mut writer = Session::new(store.clone(), config, || false, 1);
    let engine = store.engine();
    query(&mut writer, "SET lock_timeout='1s'").unwrap();
    query(&mut writer, "CREATE TABLE events(id INT PRIMARY KEY, v INT)").unwrap();
    query(&mut writer, "INSERT INTO events VALUES(1,10),(2,20),(3,30),(4,40)").unwrap();

    // Run a separate SQL session on the first projected row. The scan snapshot
    // is already pinned, and publication cannot race ahead of the writer.
    let build = |writer: &mut Session, changes: &[&str]| {
        let table = store.cache.open(database(engine), &engine.snapshot(None).unwrap(), "events".into())
            .unwrap().unwrap();
        let column = table.codec().index_column(b"v").unwrap();
        let mut once = Some(changes);
        run_ddl(engine, |ddl| ddl.create_index_with(
            "events", table.version(), b"events_v", column, fixture::IndexKind::Unique, true,
            |key, row| {
                if let Some(statements) = once.take() {
                    for sql in statements {
                        query(writer, sql).unwrap();
                    }
                }
                Ok(table.codec().backfill_entry(column, true, key, row)?.map(|row| (row.key, row.value)))
            },
        ))
    };
    let error = build(&mut writer, &["INSERT INTO events VALUES(5,10)"]).unwrap_err();
    assert_eq!(crate::into_diagnostic(error).unwrap().state, sql_error::SqlState::UNIQUE_VIOLATION);
    query(&mut writer, "DELETE FROM events WHERE id=5").unwrap();
    build(&mut writer, &[
        "UPDATE events SET v=30-v WHERE id IN (1,2)",
        "DELETE FROM events WHERE id=3",
        "UPDATE events SET id=6 WHERE id=4",
        "INSERT INTO events VALUES(7,70)",
        "BEGIN",
        "UPDATE events SET v=90 WHERE id=7",
        "ROLLBACK",
    ]).unwrap();
    query(&mut writer, "SET enable_seqscan=off").unwrap();
    for (v, id) in [(10, 2), (20, 1), (40, 6), (70, 7)] {
        assert_eq!(query(&mut writer, &format!("SELECT id FROM events WHERE v={v}")).unwrap(),
            [vec![values::ScalarValue::integer(id)]]);
    }
    assert!(query(&mut writer, "SELECT id FROM events WHERE v IN (30,90)").unwrap().is_empty());
    query(&mut writer, "INSERT INTO events VALUES(8,30),(9,90)").unwrap();
    assert!(query(&mut writer, "INSERT INTO events VALUES(10,70)").is_err());
    ClusterCatalog.validate_storage_references(engine.as_ref()).unwrap();
}
