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

use super::super::IndexBuildWrite;
use super::*;
use crate::RowWrite;

const CHILD_DIRECTORY: &str = "SEEKDB_TEST_INDEX_BUILD_DIRECTORY";
const CHILD_CHECKPOINT: &str = "SEEKDB_TEST_INDEX_BUILD_CHECKPOINT";

fn rows<'a>(instance: &Instance, writes: impl IntoIterator<Item = RowWrite<'a>>, commit: bool) {
    let engine = instance.engine();
    let current = engine.snapshot(None).unwrap();
    let table = instance.find_table(&current, "docs").unwrap().unwrap();
    let target = table.row_write_target();
    drop(current);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    for write in writes {
        instance
            .write_row::<Error>(&tx, &statement, target, write, [])
            .unwrap();
    }
    engine.end_statement(&tx, &statement, false).unwrap();
    if commit {
        engine.commit(&tx).unwrap();
    } else {
        engine.abort(&tx).unwrap();
    }
}

#[test]
fn index_build_crash_before_page_decision() {
    let Some(directory) = std::env::var_os(CHILD_DIRECTORY) else {
        return;
    };
    let directory = std::path::Path::new(&directory);
    let instance = Instance::open(directory).unwrap();
    let base = instance.create_table("docs", b"schema").unwrap();
    rows(
        &instance,
        [
            RowWrite::Insert {
                key: b"a",
                value: b"first",
            },
            RowWrite::Insert {
                key: b"b",
                value: b"second",
            },
            RowWrite::Insert {
                key: b"c",
                value: b"third",
            },
        ],
        true,
    );
    let current = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&current, "docs").unwrap().unwrap();
    drop(current);
    let build = instance
        .begin_index_build(
            "docs".into(),
            &table,
            &IndexDefinition {
                column: 16,
                name: b"words".to_vec(),
                kind: IndexKind::Fulltext {
                    additional_columns: Vec::new(),
                    parser: b"space".to_vec(),
                    properties: Vec::new(),
                },
            },
        )
        .unwrap();
    let engine = instance.engine();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    let stale = instance.write_row::<Error>(
        &tx,
        &statement,
        table.row_write_target(),
        RowWrite::Update {
            key: b"a",
            before: b"first",
            after: b"stale",
        },
        [],
    );
    assert!(matches!(
        stale,
        Err(Error::Transaction(transaction::Error::StaleSchema))
    ));
    engine.end_statement(&tx, &statement, true).unwrap();
    engine.abort(&tx).unwrap();
    let held = instance
        .engine()
        .open_held_snapshot(build.snapshot)
        .unwrap()
        .unwrap();
    std::fs::write(
        directory.join("source-version"),
        held.version().to_le_bytes(),
    )
    .unwrap();
    drop(held);

    let page_size = NonZeroUsize::new(1).unwrap();
    assert!(!instance
        .backfill_index_page::<Error>(
            base,
            build.target.tablet,
            page_size,
            &mut || Ok(()),
            &mut |key, _, after, write| write(Mutation::put(key, after.unwrap())),
        )
        .unwrap());
    rows(
        &instance,
        [
            RowWrite::Insert {
                key: b"0",
                value: b"inserted before cursor",
            },
            RowWrite::Update {
                key: b"b",
                before: b"second",
                after: b"updated",
            },
            RowWrite::Delete {
                key: b"c",
                before: b"third",
            },
        ],
        true,
    );
    rows(
        &instance,
        [RowWrite::Delete {
            key: b"b",
            before: b"updated",
        }],
        true,
    );
    rows(
        &instance,
        [RowWrite::Insert {
            key: b"b",
            value: b"reinserted",
        }],
        true,
    );
    rows(
        &instance,
        [RowWrite::Insert {
            key: b"rolledback",
            value: b"uncommitted",
        }],
        false,
    );
    if std::env::var_os(CHILD_CHECKPOINT).is_some_and(|value| value == "true") {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        for tablet in [base, build.target.tablet, build.capture] {
            instance
                .tablets()
                .flush_and_reclaim(instance.engine(), tablet, 0, deadline)
                .result
                .unwrap();
        }
        instance.checkpoint().unwrap();
    }

    instance.engine().set_memory_budget(0);
    instance
        .backfill_index_page::<Error>(
            base,
            build.target.tablet,
            page_size,
            &mut || Ok(()),
            &mut |key, _, after, write| {
                assert_eq!(key, b"b");
                assert_eq!(after, Some(b"second".as_slice()));
                write(Mutation::put(key, after.unwrap()))?;
                std::process::exit(42);
            },
        )
        .unwrap();
    panic!("page did not reach the crash boundary");
}

#[test]
fn index_build_reopens_the_snapshot_and_committed_cursor_after_crash() {
    for checkpoint in [false, true] {
        verify_recovered_index_build(checkpoint);
    }
}

#[test]
fn cancelled_build_is_cleaned_after_restart_without_touching_other_indexes() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let definition = |name: &[u8]| IndexDefinition {
        column: 16,
        name: name.to_vec(),
        kind: IndexKind::Fulltext {
                    additional_columns: Vec::new(),
            parser: b"space".to_vec(),
            properties: Vec::new(),
        },
    };
    let base = instance
        .create_table_with_indexes("docs", b"schema", vec![definition(b"existing")])
        .unwrap();
    let engine = instance.engine();
    let snapshot = engine.snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "docs").unwrap().unwrap();
    let existing = table.indexes[0].tablet;
    drop(snapshot);
    let task = instance
        .begin_index_build("docs".into(), &table, &definition(b"retry"))
        .unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    let bound_before_cleanup = instance.find_table(&snapshot, "docs").unwrap().unwrap();
    drop(snapshot);
    instance
        .write_row::<Error>(
            &writer,
            &statement,
            bound_before_cleanup.row_write_target(),
            RowWrite::Insert {
                key: b"a",
                value: b"committed",
            },
            [],
        )
        .unwrap();
    engine.end_statement(&writer, &statement, false).unwrap();
    {
        let _unrelated_ddl = instance.ddl.lock().unwrap();
        instance
            .request_index_build_cancel(base, task.target.tablet)
            .unwrap();
    }
    assert!(matches!(
        instance.clean_cancelled_index_build(base, task.target.tablet),
        Err(Error::Transaction(transaction::Error::Conflict)),
    ));
    assert!(matches!(
        instance.backfill_index_page::<Error>(
            base,
            task.target.tablet,
            NonZeroUsize::MIN,
            &mut || Ok(()),
            &mut |_, _, _, _| panic!("cancelled build entered the projector"),
        ),
        Err(Error::IndexBuildCancelled),
    ));
    engine.commit(&writer).unwrap();
    drop(instance);

    let instance = Instance::open(directory.path()).unwrap();
    assert!(
        instance
            .pending_index_build(base)
            .unwrap()
            .unwrap()
            .0
            .cancelled
    );
    instance
        .clean_cancelled_index_build(base, task.target.tablet)
        .unwrap();
    assert!(instance.pending_index_build(base).unwrap().is_none());
    assert!(instance
        .engine()
        .open_held_snapshot(task.snapshot)
        .unwrap()
        .is_none());
    let snapshot = instance.engine().snapshot(None).unwrap();
    let table = instance.find_table(&snapshot, "docs").unwrap().unwrap();
    assert_eq!(table.indexes.len(), 1);
    assert_eq!(table.indexes[0].tablet, existing);
    let read = instance.tablets().pin_read(base, &snapshot).unwrap();
    assert_eq!(
        row_image(&read, b"a").unwrap().unwrap().as_ref(),
        b"committed"
    );
    let check = &mut || Ok::<_, Error>(());
    let project = &mut |_: &[u8], _: Option<&[u8]>, _: Option<&[u8]>, _: &mut IndexBuildWrite<'_, Error>| {
        panic!("cleaned build entered the projector")
    };
    assert!(matches!(
        instance.try_publish_index(base, task.target.tablet, check, project),
        Err(Error::IndexBuildCancelled),
    ));

    let replacement = instance
        .begin_index_build("docs".into(), &bound_before_cleanup, &definition(b"retry"))
        .unwrap();
    assert_ne!(replacement.target.tablet, task.target.tablet);
    assert!(matches!(
        instance.backfill_index_page(base, task.target.tablet, NonZeroUsize::MIN, check, project),
        Err(Error::IndexBuildCancelled),
    ));
    instance
        .clean_cancelled_index_build(base, task.target.tablet)
        .unwrap();
    let (pending, _) = instance.pending_index_build(base).unwrap().unwrap();
    assert_eq!(pending.target.tablet, replacement.target.tablet);
    assert!(!pending.cancelled);
}

#[test]
fn queued_index_build_checks_the_bound_table_and_definition() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    instance.create_table("docs", b"schema").unwrap();
    let current = instance.engine().snapshot(None).unwrap();
    let bound = instance.find_table(&current, "docs").unwrap().unwrap();
    drop(current);
    let definition = IndexDefinition {
        column: 16,
        name: b"words".to_vec(),
        kind: IndexKind::Fulltext { additional_columns: Vec::new(), parser: b"space".to_vec(), properties: Vec::new() },
    };
    instance.revise_table("docs", bound.revision, b"updated schema").unwrap();
    assert!(matches!(
        instance.begin_index_build("docs".into(), &bound, &definition),
        Err(Error::Transaction(transaction::Error::StaleSchema)),
    ));
    instance.drop_table("docs").unwrap();
    instance.create_table("docs", &bound.definition).unwrap();
    assert!(matches!(
        instance.begin_index_build("docs".into(), &bound, &definition),
        Err(Error::Transaction(transaction::Error::StaleSchema)),
    ));
}

#[test]
fn contended_task_row_defers_backfill_and_publication() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let base = instance.create_table("docs", b"schema").unwrap();
    rows(
        &instance,
        [RowWrite::Insert { key: b"a", value: b"one" }],
        true,
    );
    let engine = instance.engine();
    let current = engine.snapshot(None).unwrap();
    let table = instance.find_table(&current, "docs").unwrap().unwrap();
    drop(current);
    let build = instance.begin_index_build("docs".into(), &table, &IndexDefinition {
        column: 16,
        name: b"words".to_vec(),
        kind: IndexKind::Fulltext { additional_columns: Vec::new(), parser: b"space".to_vec(), properties: Vec::new() },
    }).unwrap();
    let id = IndexBuildId { base, target: build.target.tablet };
    for (phase, expected) in [
        (Phase::Baseline { after: None }, IndexBuildProgress::More),
        (Phase::Ready, IndexBuildProgress::Published),
    ] {
        // A DROP in progress reserves the task row before committing its intent.
        let cancellation = engine.begin(Isolation::ReadCommitted, false).unwrap();
        instance.lock_pending_build(&cancellation, base).unwrap().unwrap();
        assert!(matches!(
            instance.step_index_build(id, &mut || Ok(()), &mut copy_image).unwrap(),
            IndexBuildProgress::More,
        ));
        assert_eq!(instance.pending_index_build(base).unwrap().unwrap().0.phase, phase);
        let snapshot = engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "docs").unwrap().unwrap();
        assert!(table.indexes.is_empty());
        if matches!(phase, Phase::Baseline { .. }) {
            let private = instance.tablets().pin_read(id.target, &snapshot).unwrap();
            assert!(row_image(&private, b"a").unwrap().is_none());
        }
        engine.abort(&cancellation).unwrap();
        let progress = instance.step_index_build(id, &mut || Ok(()), &mut copy_image).unwrap();
        assert!(progress == expected);
    }
    let current = engine.snapshot(None).unwrap();
    let published = instance.find_table(&current, "docs").unwrap().unwrap();
    assert_eq!(published.indexes[0].tablet, id.target);
    let read = instance.tablets().pin_read(id.target, &current).unwrap();
    assert_eq!(row_image(&read, b"a").unwrap().unwrap().as_ref(), b"one");
}

fn verify_recovered_index_build(checkpoint: bool) {
    let directory = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "catalog::build::tests::index_build_crash_before_page_decision",
        ])
        .env(CHILD_DIRECTORY, directory.path())
        .env(CHILD_CHECKPOINT, checkpoint.to_string())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));

    let instance = Instance::open(directory.path()).unwrap();
    let latest = instance.engine().snapshot(None).unwrap();
    let base = instance.find_table(&latest, "docs").unwrap().unwrap();
    assert!(base.indexes.is_empty());
    let (build, _) = instance.pending_index_build(base.tablet).unwrap().unwrap();
    assert_eq!(
        build.phase,
        Phase::Baseline {
            after: Some(b"a".to_vec())
        }
    );
    let source_scn = u64::from_le_bytes(
        std::fs::read(directory.path().join("source-version"))
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let held = instance
        .engine()
        .open_held_snapshot(build.snapshot)
        .unwrap()
        .unwrap();
    assert_eq!(held.version(), source_scn);
    assert!(held.version() < latest.version());
    let capture = instance.tablets().pin_read(build.capture, &latest).unwrap();
    let captured = capture
        .scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })
        .unwrap()
        .map(|row| {
            let (key, _) = row.unwrap();
            marker_primary(&key).unwrap().to_vec()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        captured,
        [b"0", b"b", b"b", b"b", b"c"].map(|key| key.to_vec())
    );
    drop(capture);
    let private = instance
        .tablets()
        .pin_read(build.target.tablet, &latest)
        .unwrap();
    let values = private.get_many(&[b"a", b"b", b"c"]).unwrap();
    assert_eq!(values[0].as_ref().unwrap().value.as_ref(), b"first");
    assert!(values[1].is_none());
    assert!(values[2].is_none());
    drop(private);
    drop(latest);
    drop(held);

    let mut resumed = Vec::new();
    assert!(instance
        .backfill_index_page::<Error>(
            base.tablet,
            build.target.tablet,
            NonZeroUsize::new(4).unwrap(),
            &mut || Ok(()),
            &mut |key, _, after, write| {
                let value = after.unwrap();
                resumed.push((key.to_vec(), value.to_vec()));
                write(Mutation::put(key, value))
            },
        )
        .unwrap());
    assert_eq!(
        resumed,
        [
            (b"b".to_vec(), b"second".to_vec()),
            (b"c".to_vec(), b"third".to_vec()),
        ]
    );
    assert_eq!(
        instance
            .pending_index_build(base.tablet)
            .unwrap()
            .unwrap()
            .0
            .phase,
        Phase::Ready,
    );
    verify_recovered_reconciliation(instance, directory.path(), base.tablet, build.target.tablet);
}

fn verify_recovered_reconciliation(
    instance: Instance,
    directory: &std::path::Path,
    base: TabletId,
    target: TabletId,
) {
    instance.seal_index_changes(base, target).unwrap();
    let (build, _) = instance.pending_index_build(base).unwrap().unwrap();
    let Phase::Reconcile {
        sealed,
        through,
        after: None,
    } = build.phase
    else {
        panic!("expected the sealed capture and its endpoint");
    };
    rows(
        &instance,
        [RowWrite::Update {
            key: b"b",
            before: b"reinserted",
            after: b"after seal",
        }],
        true,
    );
    let mut keys = Vec::new();
    let mut project = |key: &[u8],
                       before: Option<&[u8]>,
                       after: Option<&[u8]>,
                       write: &mut IndexBuildWrite<'_, Error>| {
        keys.push(key.to_vec());
        copy_image(key, before, after, write)
    };
    assert!(!instance
        .backfill_index_page(
            base,
            target,
            NonZeroUsize::new(2).unwrap(),
            &mut || Ok(()),
            &mut project,
        )
        .unwrap());
    drop(instance);

    let instance = Instance::open(directory).unwrap();
    let (pending, _) = instance.pending_index_build(base).unwrap().unwrap();
    assert!(matches!(
        pending.phase,
        Phase::Reconcile { sealed: id, through: end, ref after } if id == sealed && end == through
            && marker_primary(after.as_deref().unwrap()).unwrap() == b"b"
    ));
    assert!(instance
        .backfill_index_page(
            base,
            target,
            NonZeroUsize::new(8).unwrap(),
            &mut || Ok(()),
            &mut project,
        )
        .unwrap());
    assert_eq!(keys, [b"0", b"b", b"c"].map(|key| key.to_vec()));
    assert!(instance
        .engine()
        .open_held_snapshot(build.snapshot)
        .unwrap()
        .is_none());
    let (pending, _) = instance.pending_index_build(base).unwrap().unwrap();
    assert_eq!(pending.snapshot, through);
    assert_eq!(pending.phase, Phase::Ready);

    let current = instance.engine().snapshot(None).unwrap();
    let private = instance.tablets().pin_read(target, &current).unwrap();
    let values = private.get_many(&[b"0", b"a", b"b", b"c"]).unwrap();
    assert_eq!(
        values[0].as_ref().unwrap().value.as_ref(),
        b"inserted before cursor"
    );
    assert_eq!(values[1].as_ref().unwrap().value.as_ref(), b"first");
    assert_eq!(values[2].as_ref().unwrap().value.as_ref(), b"reinserted");
    assert!(values[3].is_none());
    let open = instance
        .tablets()
        .pin_read(pending.capture, &current)
        .unwrap();
    let captures = open
        .scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })
        .unwrap()
        .map(|row| marker_primary(&row.unwrap().0).unwrap().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(captures, [b"b".to_vec()]);
    verify_index_publication(&instance, base, target, &current);
}

fn copy_image(
    key: &[u8],
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    write: &mut IndexBuildWrite<'_, Error>,
) -> Result<(), Error> {
    match (before, after) {
        (_, Some(value)) => write(Mutation::put(key, value)),
        (Some(old), None) => write(Mutation::delete_row(key, Some(key), old)),
        (None, None) => Ok(()),
    }
}

fn verify_index_publication(
    instance: &Instance,
    base: TabletId,
    target: TabletId,
    before: &transaction::Snapshot,
) {
    assert_eq!(
        instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap(),
        Publish::Reconcile
    );
    instance.seal_index_changes(base, target).unwrap();
    rows(
        instance,
        std::iter::repeat_with(|| RowWrite::Update {
            key: b"b",
            before: b"after seal",
            after: b"after seal",
        })
        .take(MAX_CUTOVER_MARKERS + 1),
        true,
    );
    let page_size = NonZeroUsize::new(8).unwrap();
    assert!(instance
        .backfill_index_page(base, target, page_size, &mut || Ok(()), &mut copy_image)
        .unwrap());
    assert_eq!(
        instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap(),
        Publish::Reconcile
    );
    instance.seal_index_changes(base, target).unwrap();
    assert!(instance
        .backfill_index_page(base, target, page_size, &mut || Ok(()), &mut copy_image)
        .unwrap());
    rows(
        instance,
        [RowWrite::Insert {
            key: b"d",
            value: b"cutover tail",
        }],
        true,
    );
    let (pending, _) = instance.pending_index_build(base).unwrap().unwrap();
    assert_eq!(
        instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap(),
        Publish::Done
    );

    assert!(instance
        .find_table(before, "docs")
        .unwrap()
        .unwrap()
        .indexes
        .is_empty());
    let latest = instance.engine().snapshot(None).unwrap();
    let published = instance.find_table(&latest, "docs").unwrap().unwrap();
    assert_eq!(published.building, None);
    assert_eq!(published.indexes[0].tablet, target);
    assert!(instance.pending_index_build(base).unwrap().is_none());
    assert!(instance
        .engine()
        .open_held_snapshot(pending.snapshot)
        .unwrap()
        .is_none());
    let read = instance.tablets().pin_read(target, &latest).unwrap();
    let values = read.get_many(&[b"b", b"c", b"d"]).unwrap();
    assert_eq!(values[0].as_ref().unwrap().value.as_ref(), b"after seal");
    assert!(values[1].is_none());
    assert_eq!(values[2].as_ref().unwrap().value.as_ref(), b"cutover tail");
}
