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

use super::*;
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use engine::{Isolation, DatabaseStore};
use std::sync::{Arc, Barrier};

pub(super) fn store(path: &std::path::Path) -> DatabaseStore {
    let directory = engine::StorageDirectory::open(path, true).unwrap();
    let kv = kv::KVStore::open(path.join("kv")).unwrap();
    let rows = engine::DatabaseStore::open_rows(directory, kv_api::Store::new(kv)).unwrap();
    ClusterCatalog.initialize(&rows).unwrap();
    rows
}

#[test]
fn login_and_drop_admission_are_mutually_exclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let rows = store(tmp.path());
    let directory = Arc::new(Directory::default());
    let connected = directory.connect(&rows, DEFAULT_DATABASE).unwrap();
    assert!(directory.start_drop(DEFAULT_DATABASE).is_none());
    drop(connected);
    let dropping = directory.start_drop(DEFAULT_DATABASE).unwrap();
    assert!(matches!(
        directory.connect(&rows, DEFAULT_DATABASE),
        Err(Error::DatabaseNotFound)
    ));
    drop(dropping);
    let start = Barrier::new(2);
    std::thread::scope(|s| {
        let login = s.spawn(|| {
            start.wait();
            directory.connect(&rows, DEFAULT_DATABASE)
        });
        start.wait();
        let guard = directory.start_drop(DEFAULT_DATABASE);
        let connection = login.join().unwrap();
        assert_ne!(connection.is_ok(), guard.is_some());
    });
    assert!(directory.connect(&rows, DEFAULT_DATABASE).is_ok());
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Create,
    Rename,
    Alter,
    Drop,
    Recreate,
}

fn stage(
    engine: &DatabaseStore,
    catalog: DatabaseCatalog<'_>,
    tx: &engine::Transaction,
    name: TableName<'_>,
    change: Change,
) -> Result<()> {
    let snapshot = engine.catalog_snapshot(tx).map_err(error::Error::from)?;
    let changes = engine.catalog_transaction(tx);
    let edit = catalog.edit(&changes, &snapshot);
    match change {
        Change::Create => {
            let schema = VersionedColumns::initial(vec![ColumnDefinition::for_create(
                16,
                b"id".to_vec(),
                ColumnKind::Signed(sql_types::IntegerWidth::I32),
                4,
                1,
                false,
            )]);
            let roots = edit.new_relations(1)?;
            engine.stage_roots(tx, &[roots[0].tablet()]).map_err(error::Error::from)?;
            let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
            engine.stage_layout(tx, roots[0].tablet(), Some(&layout)).map_err(error::Error::from)?;
            edit.stage_create_table(name, (&schema).into(), &roots)
        }
        Change::Rename => edit.stage_rename_table(
            name,
            TableName {
                table: "renamed",
                ..name
            },
        ),
        Change::Alter => {
            let mut table = edit.table(name)?;
            let mut schema = table.table().schema().clone();
            schema.columns[0].definition.name = b"changed".to_vec();
            table.revise(&schema)?;
            engine.stage_tablet_write_revision(tx, table.table().tablet, table.table().revision).map_err(error::Error::from)?;
            edit.stage_table(table, TableChange::Columns { not_null: &[], primary_name: None, primary_include: &[] })
        }
        Change::Drop | Change::Recreate => {
            let table = edit.table(name)?;
            let root = table.table().tablet;
            engine.stage_retire_tablets(tx, &[root]).map_err(error::Error::from)?;
            engine.stage_layout(tx, root, None).map_err(error::Error::from)?;
            edit.dependency_closure(
                &[ObjectAddress::relation(table.table().oid)],
                DropBehavior::Restrict,
            )?
            .apply()?;
            if matches!(change, Change::Recreate) {
                stage(engine, catalog, tx, name, Change::Create)?;
            }
            Ok(())
        }
    }
}

#[test]
fn paused_cache_fills_across_two_databases() -> error::Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let rows = store(tmp.path());
    let engine = &rows;
    let catalog = ClusterCatalog;
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    catalog
        .edit(&engine.catalog_transaction(&tx), &engine.snapshot(None)?)
        .stage_create_database(Oid(10), "peer")?;
    engine.commit(&tx)?;
    let view = engine.snapshot(None)?;
    let other_db = catalog.database(&view, "peer")?;
    let catalog = catalog.database(&view, DEFAULT_DATABASE)?;
    drop(view);
    let mut prior = None;
    for (i, change) in [
        Change::Create,
        Change::Alter,
        Change::Recreate,
        Change::Rename,
        Change::Drop,
    ]
    .into_iter()
    .enumerate()
    {
        for commit in [false, true] {
            let name = TableName {
                schema: "public",
                table: if i == 4 { "renamed" } else { "same" },
            };
            let peer = name;
            let before = engine.snapshot(None)?;
            let local = catalog.local(&before);
            let other = other_db.local(&before);
            let old = local.class(name.table, Oid(2200))?;
            assert_eq!(old, other.class(name.table, Oid(2200))?);
            let cache = Cache::default();
            let key = qualified(name.table, Oid(2200));
            let tablet = local.db.root(Class::NAME_INDEX);
            let (ready, paused) = std::sync::mpsc::sync_channel(0);
            std::thread::scope(|s| {
                let cache = &cache;
                let (resume, waiting) = std::sync::mpsc::sync_channel(0);
                let before = &before;
                let key = key.as_slice();
                let reader = s.spawn(move || {
                    cache.load(before, tablet, key, || {
                        let found = local.class(name.table, Oid(2200))?;
                        ready.send(()).unwrap();
                        waiting.recv().unwrap();
                        Ok(found)
                    })
                });
                paused.recv().unwrap();
                let result = (|| -> error::Result<_> {
                    let tx = engine.begin(Isolation::ReadCommitted, false)?;
                    stage(engine, catalog, &tx, name, change)?;
                    assert_eq!(
                        catalog
                            .local(&engine.snapshot(None)?)
                            .class(name.table, Oid(2200))?,
                        old
                    );
                    if commit {
                        engine.commit(&tx)?;
                    } else {
                        engine.abort(&tx)?;
                    }
                    let now = engine.snapshot(None)?;
                    let expected = catalog.local(&now).class(name.table, Oid(2200))?;
                    let peer_value = cache.open(other_db, &now, peer)?;
                    assert_eq!(
                        peer_value.as_ref().map(|t| t.oid()),
                        old.as_ref().map(|c| c.oid)
                    );
                    let current = cache.open(catalog, &now, name)?;
                    assert_eq!(
                        current.as_ref().map(|t| t.oid()),
                        expected.as_ref().map(|c| c.oid)
                    );
                    if let (Some(a), Some(b)) = (&current, &peer_value) {
                        assert_ne!(a.leaf().unwrap().base.tablet, b.leaf().unwrap().base.tablet);
                    }
                    if !commit {
                        assert_eq!(expected, old);
                    }
                    if commit && matches!(change, Change::Alter) {
                        assert_eq!(current.unwrap().codec().columns()[0].name, b"changed");
                        assert_eq!(peer_value.unwrap().codec().columns()[0].name, b"id");
                    }
                    Ok(expected)
                })();
                resume.send(()).unwrap();
                assert_eq!(reader.join().unwrap()?, old);
                let expected = result?;
                let now = engine.snapshot(None)?;
                let hit: Option<Class> =
                    cache.load(&now, tablet, key, || panic!("new fill lost: {change:?}"))?;
                assert_eq!(hit, expected);
                if commit {
                    if matches!(change, Change::Recreate) {
                        assert_ne!(prior, hit.as_ref().map(|c| c.oid));
                    }
                    prior = hit.map(|c| c.oid);
                }
                // Rollbacks consume IDs too. Mirror both outcomes so the
                // next iteration still exercises identical local OIDs.
                let tx = engine.begin(Isolation::ReadCommitted, false)?;
                stage(engine, other_db, &tx, peer, change)?;
                if commit {
                    engine.commit(&tx)?;
                } else {
                    engine.abort(&tx)?;
                }
                Ok::<_, error::Error>(())
            })?;
        }
    }
    Ok(ClusterCatalog.validate_storage_references(engine)?)
}

#[test]
fn descriptor_fill_cannot_overwrite_new_revision() -> Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let rows = store(tmp.path());
    let engine = &rows;
    let catalog = ClusterCatalog;
    let name = TableName::from("example");
    let peer = name;
    let tx = engine.begin(Isolation::ReadCommitted, false).map_err(error::Error::from)?;
    catalog
        .edit(&engine.catalog_transaction(&tx), &engine.snapshot(None).map_err(error::Error::from)?)
        .stage_create_database(Oid(10), "peer")?;
    engine.commit(&tx).map_err(error::Error::from)?;
    let view = engine.snapshot(None).map_err(error::Error::from)?;
    let other_db = catalog.database(&view, "peer")?;
    let catalog = catalog.database(&view, DEFAULT_DATABASE)?;
    drop(view);
    let tx = engine.begin(Isolation::ReadCommitted, false).map_err(error::Error::from)?;
    stage(engine, catalog, &tx, name, Change::Create)?;
    stage(engine, other_db, &tx, peer, Change::Create)?;
    engine.commit(&tx).map_err(error::Error::from)?;
    let before = engine.snapshot(None).map_err(error::Error::from)?;
    let r = catalog.local(&before);
    let class = r.class(name.table, Oid(2200))?.unwrap();
    let cache = Cache::default();
    let root = r.db.root(Class::DEF.oid);
    let key = row_store::key(i64::from(class.oid));
    let initial = catalog.with_cache(&cache).reader(&before).require::<Class>(class.oid)?;
    assert_eq!(initial._revision, class._revision);
    let old = cache.load(&before, root, &key, || {
        let old = r.open(&class)?.into_descriptor()?;
        let neighbor = cache.open(other_db, &before, peer)?.unwrap();
        assert_eq!(neighbor.oid(), old.oid());
        assert_eq!(neighbor.version(), old.version());
        assert_ne!(
            neighbor.leaf().unwrap().base.tablet,
            old.leaf().unwrap().base.tablet
        );
        let tx = engine.begin(Isolation::ReadCommitted, false).map_err(error::Error::from)?;
        stage(engine, catalog, &tx, name, Change::Alter)?;
        engine.commit(&tx).map_err(error::Error::from)?;
        let current = cache.open(catalog, &engine.snapshot(None).map_err(error::Error::from)?, name)?.unwrap();
        assert_eq!(current.codec().columns()[0].name, b"changed");
        let still_peer = cache
            .open(other_db, &engine.snapshot(None).map_err(error::Error::from)?, peer)?
            .unwrap();
        assert_eq!(still_peer.version(), neighbor.version());
        assert_eq!(
            still_peer.leaf().unwrap().base.tablet,
            neighbor.leaf().unwrap().base.tablet
        );
        assert_eq!(still_peer.codec().columns()[0].name, b"id");
        Ok(old)
    })?;
    assert_eq!(old.codec().columns()[0].name, b"id");
    let now = engine.snapshot(None).map_err(error::Error::from)?;
    // Both lookups use the same pg_class key and publication generation.
    let reader = catalog.with_cache(&cache).reader(&now);
    let changed = reader.require::<Class>(class.oid)?;
    assert_ne!(changed._revision, initial._revision);
    let hot: Relation = cache.load(&now, root, &key, || {
        panic!("stale descriptor displaced current revision")
    })?;
    let cached: Option<Class> = cache.load(&now, root, &key, || {
        panic!("class tuple was not retained beside the descriptor")
    })?;
    assert_eq!(cached.unwrap()._revision, changed._revision);
    assert_eq!(hot.codec().columns()[0].name, b"changed");
    assert_ne!(hot.version(), old.version());
    let current = catalog.find_table(&now, name)?.unwrap().into_descriptor()?;
    assert_eq!(hot.version(), current.version());
    assert_eq!(
        hot.leaf().unwrap().base.tablet,
        current.leaf().unwrap().base.tablet
    );
    Ok(())
}

#[test]
fn composite_oid_fills_across_two_databases() -> error::Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let rows = store(tmp.path());
    let engine = &rows;
    let catalog = ClusterCatalog;
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    catalog
        .edit(&engine.catalog_transaction(&tx), &engine.snapshot(None)?)
        .stage_create_database(Oid(10), "peer")?;
    engine.commit(&tx)?;
    let view = engine.snapshot(None)?;
    let other_db = catalog.database(&view, "peer")?;
    let catalog = catalog.database(&view, DEFAULT_DATABASE)?;
    drop(view);
    let mut name = TableName::from("same");
    for change in [
        Change::Create,
        Change::Alter,
        Change::Recreate,
        Change::Rename,
        Change::Drop,
    ] {
        for commit in [false, true] {
            let peer = name;
            let before = engine.snapshot(None)?;
            let local = catalog.local(&before);
            let other = other_db.local(&before);
            let old = local.class(name.table, Oid(2200))?;
            assert_eq!(old, other.class(name.table, Oid(2200))?);
            let tx = engine.begin(Isolation::ReadCommitted, false)?;
            stage(engine, catalog, &tx, name, change)?;
            let private = engine.catalog_snapshot(&tx)?;
            let new = catalog.local(&private).class(name.table, Oid(2200))?;
            // Before CREATE the same OID lookup must miss. On RECREATE,
            // holding the old OID tests removal of the old composite type.
            let oid = old.as_ref().or(new.as_ref()).unwrap().reltype;
            let key = row_store::key(i64::from(oid));
            let root = local.db.root(TypeDefinition::DEF.oid);
            let cache = Cache::default();
            let previous = local.get::<TypeDefinition>(oid)?;
            let delayed = cache.load(&before, root, &key, || {
                let found = local.get::<TypeDefinition>(oid)?;
                if commit {
                    engine.commit(&tx).map_err(error::Error::from)?;
                } else {
                    engine.abort(&tx).map_err(error::Error::from)?;
                }
                let now = engine.snapshot(None).map_err(error::Error::from)?;
                let mut current = catalog.local(&now);
                let mut unaffected = other_db.local(&now);
                current.cache = Some(&cache);
                unaffected.cache = Some(&cache);
                assert_eq!(unaffected.get::<TypeDefinition>(oid)?, previous);
                let value = current.get::<TypeDefinition>(oid)?;
                assert_eq!(value, catalog.local(&now).get::<TypeDefinition>(oid)?);
                if !commit {
                    assert_eq!(value, previous);
                } else {
                    match change {
                        Change::Create => assert_eq!(value.unwrap().typname, "same"),
                        Change::Rename => assert_eq!(value.unwrap().typname, "renamed"),
                        Change::Drop | Change::Recreate => assert!(value.is_none()),
                        Change::Alter => assert_eq!(value, previous),
                    }
                }
                Ok(found)
            })?;
            assert_eq!(delayed, previous);
            let now = engine.snapshot(None)?;
            let hit: Option<TypeDefinition> = cache.load(&now, root, &key, || panic!("lost OID fill"))?;
            assert_eq!(hit, catalog.local(&now).get::<TypeDefinition>(oid)?);
            let mirror = engine.begin(Isolation::ReadCommitted, false)?;
            stage(engine, other_db, &mirror, peer, change)?;
            if commit {
                engine.commit(&mirror)?;
            } else {
                engine.abort(&mirror)?;
            }
        }
        if matches!(change, Change::Rename) {
            name.table = "renamed";
        }
    }
    Ok(ClusterCatalog.validate_storage_references(engine)?)
}

#[test]
fn catalog_oid_batches_span_transactions_and_skip_unused_ids_on_restart() -> error::Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let first = u64::from(Oid::FIRST_USER.0);
    let batch = 8192;
    let allocate = |engine: &DatabaseStore, count| -> error::Result<_> {
        let tx = engine.begin(Isolation::ReadCommitted, false)?;
        let view = engine.catalog_snapshot(&tx)?;
        let read = ClusterCatalog
            .database(&view, DEFAULT_DATABASE)?
            .local(&view);
        let writer = Writer {
            read,
            tx: &engine.catalog_transaction(&tx),
        };
        let ids = writer.ids(count)?;
        engine.abort(&tx)?;
        Ok(ids)
    };
    {
        let engine = store(tmp.path());
        assert_eq!(allocate(&engine, 1)?, first..first + 1);
        assert_eq!(allocate(&engine, 8190)?, first + 1..first + batch - 1);
        // A contiguous request straddles two reservations.
        assert_eq!(allocate(&engine, 3)?, first + batch - 1..first + batch + 2);
    }
    let next = first + 2 * batch;
    assert_eq!(allocate(&store(tmp.path()), 1)?, next..next + 1);
    Ok(())
}

#[test]
fn concurrent_catalog_oid_batches_are_disjoint() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = &store(tmp.path());
    let start = &Barrier::new(8);
    let mut ranges = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                    let view = engine.catalog_snapshot(&tx).unwrap();
                    let read = ClusterCatalog
                        .database(&view, DEFAULT_DATABASE)
                        .unwrap()
                        .local(&view);
                    let writer = Writer {
                        read,
                        tx: &engine.catalog_transaction(&tx),
                    };
                    start.wait();
                    let ranges: Vec<_> = (0..32).map(|_| writer.ids(129).unwrap()).collect();
                    engine.abort(&tx).unwrap();
                    ranges
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    ranges.sort_by_key(|range| range.start);
    let mut next = u64::from(Oid::FIRST_USER.0);
    for range in ranges {
        assert_eq!(range, next..next + 129);
        next = range.end;
    }
}

#[test]
fn bounded_catalog_ids_survive_abort_and_restart() -> error::Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    for restart in [false, true] {
        let rows = store(tmp.path());
        let engine = &rows;
        let catalog = ClusterCatalog;
        let tx = engine.begin(Isolation::ReadCommitted, false)?;
        let view = engine.catalog_snapshot(&tx)?;
        for read in [
            catalog.shared(&view),
            catalog.database(&view, DEFAULT_DATABASE)?.local(&view),
        ] {
            let writer = Writer { read, tx: &engine.catalog_transaction(&tx) };
            if !restart {
                // A reservation advances the counter in constant space.
                let next = writer.oid()?.0 as usize + 1;
                let last = u32::MAX as usize;
                assert_eq!(writer.ids(last - next)?, next as u64..last as u64);
                assert!(matches!(writer.ids(2), Err(Error::IdExhausted)));
                assert_eq!(writer.oid()?, Oid(u32::MAX));
            }
            assert!(matches!(writer.oid(), Err(Error::IdExhausted)));
        }
        engine.abort(&tx)?;
    }
    Ok(())
}

#[test]
fn local_filenodes_cannot_be_imported_from_another_database() -> Result<()> {
    let db = DatabaseId(42);
    let peer = DatabaseId(43);
    let local = LocalTabletId(u32::MAX);
    assert_eq!(db.local_tablet(db.tablet(local))?, local);
    assert!(matches!(
        db.local_tablet(peer.tablet(local)),
        Err(Error::InvalidCatalog)
    ));
    Ok(())
}

#[test]
fn adding_a_dependency_does_not_probe_non_unique_indexes() -> error::Result<()> {
    let tmp = tempfile::tempdir()?;
    let engine = store(tmp.path());
    let db = ClusterCatalog.database(&engine.snapshot(None)?, DEFAULT_DATABASE)?;
    let add = |edges: &[(ObjectAddress, ObjectAddress)]| -> error::Result<u64> {
        let tx = engine.begin(Isolation::ReadCommitted, false)?;
        let view = engine.catalog_snapshot(&tx)?;
        let writer = Writer { read: db.local(&view), tx: &engine.catalog_transaction(&tx) };
        let before = engine::thread_block_reads();
        for &(from, to) in edges {
            writer.record_dependency(from, to, DependencyKind::Normal)?;
        }
        let reads = engine::thread_block_reads() - before;
        engine.commit(&tx)?;
        Ok(reads)
    };
    let [a, b, c, d] = [1, 2, 3, 4].map(|n| ObjectAddress::relation(Oid(FIRST + n)));
    add(&[(a, b), (c, d)])?;
    engine.checkpoint()?;

    // The primary key grows, but both secondary keys fall inside old blocks.
    assert_eq!(add(&[(a, c)])?, 0);
    let view = engine.snapshot(None)?;
    let read = db.local(&view);
    let edges = read.outgoing(a)?;
    assert_eq!(edges.iter().map(|e| e.refobjid).collect::<Vec<_>>(), [b.object_id, c.object_id]);
    assert_eq!(read.incoming(c)?, [edges[1].clone()]);
    let retained = read.incoming(d)?;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].objid, c.object_id);
    Ok(())
}

#[test]
fn unique_catalog_index_rejects_the_same_name_with_a_new_oid() -> error::Result<()> {
    let tmp = tempfile::tempdir()?;
    let engine = store(tmp.path());
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let view = engine.catalog_snapshot(&tx)?;
    let read = ClusterCatalog.database(&view, DEFAULT_DATABASE)?.local(&view);
    let writer = Writer { read, tx: &engine.catalog_transaction(&tx) };
    let mut duplicate = read.require::<Namespace>(PG_CATALOG)?;
    duplicate.oid = writer.oid()?;
    let error = writer.insert(&duplicate).unwrap_err();
    engine.abort(&tx)?;
    assert!(matches!(
        engine::transaction_failure(&error.into()),
        Some(error::transaction::Failure::DuplicateKey { .. })
    ));
    Ok(())
}

#[test]
fn catalog_primary_keys_reject_out_of_range_oids() -> Result<()> {
    let row = Namespace {
        oid: Oid(u32::MAX),
        nspname: "app".into(),
        nspacl: None,
        nspowner: Oid(10),
    };
    let bytes = row.encode(Some(42))?;
    assert_eq!(Namespace::decode(i64::from(u32::MAX), &bytes)?, row);
    for key in [-1, i64::from(u32::MAX) + 1] {
        assert!(matches!(
            Namespace::decode(key, &bytes),
            Err(Error::InvalidCatalog)
        ));
    }
    Ok(())
}
