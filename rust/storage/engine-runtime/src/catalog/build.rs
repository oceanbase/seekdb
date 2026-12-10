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

use std::{
    num::{NonZeroU64, NonZeroUsize},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use tablet_storage::{TabletRead, TabletStore};
use transaction::{
    Engine, Isolation, Mutation, ScanRange, SnapshotId, Statement, TabletId, Transaction,
    WriteTarget,
};

use super::{
    Index, IndexBuildRows, IndexDefinition, IndexKind, TABLET, Table, TableName, decode_bytes,
    decode_tablet, encode_bytes,
};
use crate::{Error, Instance};

pub(super) const KEY_TAG: u8 = 2;
const FORMAT: &[u8; 4] = b"IDX1";

#[derive(Debug, Eq, PartialEq)]
enum Baseline {
    Scan { after: Option<Vec<u8>> },
    Ready,
}

struct Build {
    revision: NonZeroU64,
    table_key: Vec<u8>,
    target: Index,
    capture: TabletId,
    snapshot: SnapshotId,
    baseline: Baseline,
}

fn build_key(base: TabletId) -> [u8; 9] {
    let mut key = [KEY_TAG; 9];
    key[1..].copy_from_slice(&base.0.to_le_bytes());
    key
}

impl Build {
    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::from(FORMAT.as_slice());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&self.snapshot.0.get().to_le_bytes());
        value.extend_from_slice(&self.capture.0.to_le_bytes());
        encode_bytes(&mut value, &self.table_key);
        self.target.encode_into(&mut value);
        match &self.baseline {
            Baseline::Scan { after: None } => value.push(0),
            Baseline::Scan { after: Some(after) } => {
                value.push(1);
                encode_bytes(&mut value, after);
            }
            Baseline::Ready => value.push(2),
        }
        value
    }

    fn decode(base: TabletId, value: &[u8]) -> Result<Self, Error> {
        let value = value.strip_prefix(FORMAT).ok_or(Error::InvalidCatalog)?;
        let (revision, rest) = value.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (snapshot, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (capture, rest) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let capture = decode_tablet(capture)?;
        let (table_key, rest) = decode_bytes(rest)?;
        let (target, rest) = Index::decode_from(rest, false)?;
        let baseline = match rest {
            [0] => Baseline::Scan { after: None },
            [1, bytes @ ..] => {
                let (after, tail) = decode_bytes(bytes)?;
                if !tail.is_empty() {
                    return Err(Error::InvalidCatalog);
                }
                Baseline::Scan {
                    after: Some(after.to_vec()),
                }
            }
            [2] => Baseline::Ready,
            _ => return Err(Error::InvalidCatalog),
        };
        if !table_key.starts_with(&[1])
            || base == target.tablet
            || base == capture
            || target.tablet == capture
            || !matches!(target.kind, IndexKind::Fulltext { .. })
        {
            return Err(Error::InvalidCatalog);
        }
        let revision =
            NonZeroU64::new(u64::from_le_bytes(*revision)).ok_or(Error::InvalidCatalog)?;
        let snapshot =
            NonZeroU64::new(u64::from_le_bytes(*snapshot)).ok_or(Error::InvalidCatalog)?;
        Ok(Self {
            revision,
            table_key: table_key.to_vec(),
            target,
            capture,
            snapshot: SnapshotId(snapshot),
            baseline,
        })
    }
}

pub(super) fn validate_root(
    engine: &Engine,
    tablets: &TabletStore,
    catalog: &TabletRead,
    base: TabletId,
    value: &[u8],
) -> Result<(), Error> {
    let build = Build::decode(base, value)?;
    let source = catalog
        .get_many(&[&build.table_key])
        .map_err(Error::Tablet)?
        .pop()
        .flatten()
        .ok_or(Error::InvalidCatalog)?;
    let table = Table::decode(&source.value)?;
    if table.tablet != base
        || table.revision != build.revision
        || table.building != Some(build.target.tablet)
        || table.indexes.iter().any(|index| {
            index.tablet == build.target.tablet
                || index.name.eq_ignore_ascii_case(&build.target.name)
        })
    {
        return Err(Error::InvalidCatalog);
    }
    tablets.pin(build.target.tablet).map_err(Error::Tablet)?;
    tablets.pin(build.capture).map_err(Error::Tablet)?;
    engine
        .open_held_snapshot(build.snapshot)
        .map_err(Error::Transaction)?
        .ok_or(Error::InvalidCatalog)?;
    Ok(())
}

pub(super) fn validate_table_build(catalog: &TabletRead, table: &Table) -> Result<(), Error> {
    let Some(target) = table.building else {
        return Ok(());
    };
    let row = catalog
        .get_many(&[&build_key(table.tablet)])
        .map_err(Error::Tablet)?
        .pop()
        .flatten()
        .ok_or(Error::InvalidCatalog)?;
    let build = Build::decode(table.tablet, &row.value)?;
    if build.target.tablet != target {
        return Err(Error::InvalidCatalog);
    }
    Ok(())
}

impl Instance {
    /// Commit an unpublished target and its source snapshot together.
    fn begin_index_build(
        &self,
        name: TableName<'_>,
        expected: WriteTarget,
        definition: IndexDefinition,
    ) -> Result<Build, Error> {
        definition.validate()?;
        if !matches!(definition.kind, IndexKind::Fulltext { .. }) {
            return Err(Error::InvalidCatalog);
        }
        let table_key = name.key()?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let before = self
            .table_record(&current, name)?
            .ok_or(Error::TableNotFound)?;
        let mut table = Table::decode(&before)?;
        if table.tablet != expected.tablet {
            return Err(Error::Transaction(transaction::Error::StaleSchema));
        }
        if table
            .indexes
            .iter()
            .any(|index| index.name.eq_ignore_ascii_case(&definition.name))
        {
            return Err(Error::IndexExists);
        }
        if Some(table.revision) != expected.schema_version {
            return Err(Error::Transaction(transaction::Error::StaleSchema));
        }
        if table.building.is_some() {
            return Err(Error::Transaction(transaction::Error::Conflict));
        }
        let revision = table.next_revision()?;
        let key = build_key(table.tablet);
        let catalog = self
            .tablets
            .pin_read(TABLET, &current)
            .map_err(Error::Tablet)?;
        if catalog
            .get_many(&[&key])
            .map_err(Error::Tablet)?
            .pop()
            .flatten()
            .is_some()
        {
            return Err(Error::Transaction(transaction::Error::Conflict));
        }
        drop(catalog);
        drop(current);

        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            self.engine
                .stage_write_schema(&tx, &[table.tablet], revision)
                .map_err(Error::Transaction)?;
            let roots = self.stage_create_tablets(&tx, 1)?;
            let target = Index {
                tablet: roots[0],
                column: definition.column,
                name: definition.name,
                kind: definition.kind,
            };
            let source_id = NonZeroU64::new(tx.id().0).ok_or(Error::InvalidCatalog)?;
            let build = Build {
                revision,
                table_key,
                target,
                capture: roots[1],
                snapshot: SnapshotId(source_id),
                baseline: Baseline::Scan { after: None },
            };
            self.engine
                .stage_hold_snapshot(&tx, build.snapshot)
                .map_err(Error::Transaction)?;
            self.change_catalog_record(&tx, &key, None, Some(&build.encode()))?;
            table.revision = revision;
            table.building = Some(build.target.tablet);
            self.change_catalog_record(
                &tx,
                &build.table_key,
                Some(&before),
                Some(&table.encode()),
            )?;
            Ok(build)
        })();
        self.finish_catalog(&tx, staged)
    }

    fn pending_index_build(&self, base: TabletId) -> Result<Option<(Build, Arc<[u8]>)>, Error> {
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let catalog = self
            .tablets
            .pin_read(TABLET, &snapshot)
            .map_err(Error::Tablet)?;
        let Some(row) = catalog
            .get_many(&[&build_key(base)])
            .map_err(Error::Tablet)?
            .pop()
            .flatten()
        else {
            return Ok(None);
        };
        Ok(Some((Build::decode(base, &row.value)?, row.value)))
    }

    pub(crate) fn capture_index_change(
        &self,
        tx: &Transaction,
        statement: &Statement,
        base: TabletId,
        target: TabletId,
        primary: &[u8],
    ) -> Result<(), Error> {
        // The base write already enrolled this transaction. The capture tablet
        // cannot rotate until its source writers have finished.
        let (build, _) = self
            .pending_index_build(base)?
            .ok_or(Error::InvalidCatalog)?;
        if build.target.tablet != target {
            return Err(Error::InvalidCatalog);
        }
        let length = u32::try_from(primary.len()).map_err(|_| Error::InvalidCatalog)?;
        let mut marker = Vec::with_capacity(4 + primary.len() + 8);
        marker.extend_from_slice(&length.to_be_bytes());
        marker.extend_from_slice(primary);
        // Markers for one primary are adjacent, and separate transactions have separate keys.
        marker.extend_from_slice(&tx.id().0.to_be_bytes());
        self.engine
            .write_statement_batch(tx, statement, build.capture, &[Mutation::put(&marker, b"")])
            .map_err(Error::Transaction)
    }

    /// Commit one page and its exclusive primary-key cursor as one transaction.
    fn backfill_index_page<E: From<Error>>(
        &self,
        base: TabletId,
        target: TabletId,
        page: NonZeroUsize,
        check: &mut impl FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<bool, E> {
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let (mut build, record) = self
            .pending_index_build(base)?
            .ok_or(Error::IndexNotFound)?;
        if build.target.tablet != target {
            return Err(Error::InvalidCatalog.into());
        }
        let Baseline::Scan { after } = &build.baseline else {
            return Ok(true);
        };
        let held = self
            .engine
            .open_held_snapshot(build.snapshot)
            .map_err(Error::Transaction)?
            .ok_or(Error::InvalidCatalog)?;
        let source = self.tablets.pin_read(base, &held).map_err(Error::Tablet)?;
        let mut rows = source
            .scan(ScanRange {
                lower: after.as_deref().map_or(Unbounded, Excluded),
                upper: Unbounded,
                reverse: false,
                limit: page.get().saturating_add(1),
            })
            .map_err(Error::Tablet)?;

        check()?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let statement = self
                .engine
                .begin_statement(&tx)
                .map_err(Error::Transaction)?;
            let result: Result<_, E> = (|| {
                let mut last = None;
                let mut write = |mutation: Mutation<'_>| {
                    self.write_backfill_mutation(&tx, &statement, &build.target, mutation)
                        .map_err(E::from)
                };
                for row in rows.by_ref().take(page.get()) {
                    check()?;
                    let (primary, value) = row.map_err(Error::Tablet)?;
                    project(&primary, None, Some(&value.value), &mut write)?;
                    last = Some(primary.to_vec());
                }
                check()?;
                let more = rows.next().transpose().map_err(Error::Tablet)?.is_some();
                if more {
                    Ok(Baseline::Scan { after: last })
                } else {
                    Ok(Baseline::Ready)
                }
            })();
            let end = self.engine.end_statement(&tx, &statement, result.is_err());
            build.baseline = result?;
            end.map_err(Error::Transaction)?;
            self.change_catalog_record(
                &tx,
                &build_key(base),
                Some(&record),
                Some(&build.encode()),
            )?;
            Ok(build.baseline == Baseline::Ready)
        })();
        self.finish_catalog(&tx, staged)
    }
}

#[cfg(test)]
mod tests {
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
                table.write_target(),
                IndexDefinition {
                    column: 16,
                    name: b"words".to_vec(),
                    kind: IndexKind::Fulltext {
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
        assert!(
            !instance
                .backfill_index_page::<Error>(
                    base,
                    build.target.tablet,
                    page_size,
                    &mut || Ok(()),
                    &mut |key, _, after, write| write(Mutation::put(key, after.unwrap())),
                )
                .unwrap()
        );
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
            build.baseline,
            Baseline::Scan {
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
                key[4..key.len() - 8].to_vec()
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
        assert!(
            instance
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
                .unwrap()
        );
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
                .baseline,
            Baseline::Ready,
        );
    }
}
