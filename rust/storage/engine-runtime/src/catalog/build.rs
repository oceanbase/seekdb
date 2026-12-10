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
    Engine, Isolation, Mutation, ScanRange, Snapshot, SnapshotId, Statement, TabletId, Transaction,
};

use super::{
    decode_bytes, decode_tablet, encode_bytes, Index, IndexBuildRows, IndexDefinition, IndexKind,
    Table, TableName, TABLET,
};
use crate::rows::IndexCapture;
use crate::{Error, Instance};

pub(super) const KEY_TAG: u8 = 2;
const FORMAT: &[u8; 4] = b"IDX1";
const MAX_CUTOVER_MARKERS: usize = 64;
const MAX_CUTOVER_BYTES: usize = 256 * 1024;

#[derive(Debug, Eq, PartialEq)]
enum Phase {
    Baseline {
        after: Option<Vec<u8>>,
    },
    Ready,
    Reconcile {
        sealed: TabletId,
        through: SnapshotId,
        after: Option<Vec<u8>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexBuildId {
    base: TabletId,
    target: TabletId,
}

pub struct IndexBuildJob {
    pub id: IndexBuildId,
    pub cancelled: bool,
}

pub struct IndexBuildSource {
    pub table: Table,
    pub definition: IndexDefinition,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum IndexBuildProgress {
    More,
    Published,
    Gone,
    Cancelling,
}

#[derive(Debug, Eq, PartialEq)]
enum Publish {
    Done,
    Reconcile,
    Retry,
}

struct Build {
    revision: NonZeroU64,
    table_key: Vec<u8>,
    target: Index,
    capture: TabletId,
    snapshot: SnapshotId,
    phase: Phase,
    cancelled: bool,
}

fn build_key(base: TabletId) -> [u8; 9] {
    let mut key = [KEY_TAG; 9];
    key[1..].copy_from_slice(&base.0.to_le_bytes());
    key
}

fn encode_cursor(value: &mut Vec<u8>, after: &Option<Vec<u8>>) {
    value.push(u8::from(after.is_some()));
    if let Some(after) = after {
        encode_bytes(value, after);
    }
}

fn decode_cursor(value: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    match value {
        [0] => Ok(None),
        [1, rest @ ..] => {
            let (after, tail) = decode_bytes(rest)?;
            if !tail.is_empty() {
                return Err(Error::InvalidCatalog);
            }
            Ok(Some(after.to_vec()))
        }
        _ => Err(Error::InvalidCatalog),
    }
}

impl Build {
    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::from(FORMAT.as_slice());
        value.push(u8::from(self.cancelled));
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&self.snapshot.0.get().to_le_bytes());
        value.extend_from_slice(&self.capture.0.to_le_bytes());
        encode_bytes(&mut value, &self.table_key);
        self.target.encode_into(&mut value);
        match &self.phase {
            Phase::Baseline { after } => {
                value.push(0);
                encode_cursor(&mut value, after);
            }
            Phase::Ready => value.push(1),
            Phase::Reconcile {
                sealed,
                through,
                after,
            } => {
                value.push(2);
                value.extend_from_slice(&sealed.0.to_le_bytes());
                value.extend_from_slice(&through.0.get().to_le_bytes());
                encode_cursor(&mut value, after);
            }
        }
        value
    }

    fn decode(base: TabletId, value: &[u8]) -> Result<Self, Error> {
        let value = value.strip_prefix(FORMAT).ok_or(Error::InvalidCatalog)?;
        let (cancelled, value) = match value {
            [0, rest @ ..] => (false, rest),
            [1, rest @ ..] => (true, rest),
            _ => return Err(Error::InvalidCatalog),
        };
        let (revision, rest) = value.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (snapshot, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (capture, rest) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let capture = decode_tablet(capture)?;
        let (table_key, rest) = decode_bytes(rest)?;
        let (target, rest) = Index::decode_from(rest, false)?;
        let phase = match rest {
            [0, cursor @ ..] => Phase::Baseline {
                after: decode_cursor(cursor)?,
            },
            [1] => Phase::Ready,
            [2, rest @ ..] => {
                let (sealed, rest) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
                let (through, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                let sealed = decode_tablet(sealed)?;
                if [base, target.tablet, capture].contains(&sealed) {
                    return Err(Error::InvalidCatalog);
                }
                let through =
                    NonZeroU64::new(u64::from_le_bytes(*through)).ok_or(Error::InvalidCatalog)?;
                let after = decode_cursor(rest)?;
                if let Some(key) = &after {
                    marker_primary(key)?;
                }
                Phase::Reconcile {
                    sealed,
                    through: SnapshotId(through),
                    after,
                }
            }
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
            phase,
            cancelled,
        })
    }
}

fn marker_primary(marker: &[u8]) -> Result<&[u8], Error> {
    let (length, rest) = marker.split_first_chunk().ok_or(Error::InvalidCatalog)?;
    let (primary, suffix) = rest
        .split_at_checked(u32::from_be_bytes(*length) as usize)
        .ok_or(Error::InvalidCatalog)?;
    if suffix.len() != 8 {
        return Err(Error::InvalidCatalog);
    }
    Ok(primary)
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
    if let Phase::Reconcile {
        sealed, through, ..
    } = build.phase
    {
        tablets.pin(sealed).map_err(Error::Tablet)?;
        engine
            .open_held_snapshot(through)
            .map_err(Error::Transaction)?
            .ok_or(Error::InvalidCatalog)?;
    }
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
    pub fn create_resumable_index<'a, E: From<Error>>(
        &self,
        name: impl Into<TableName<'a>>,
        expected: &Table,
        definition: IndexDefinition,
        mut check: impl FnMut() -> Result<(), E>,
        suspending: impl FnOnce() -> bool,
        mut project: impl FnMut(
            &[u8],
            Option<&[u8]>,
            Option<&[u8]>,
            &mut super::IndexBuildWrite<'_, E>,
        ) -> Result<(), E>,
    ) -> Result<(), E> {
        let name = name.into();
        let build = loop {
            check()?;
            match self.begin_index_build(name, expected, &definition) {
                Err(Error::Transaction(transaction::Error::Conflict)) => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                result => break result?,
            }
        };
        let id = IndexBuildId {
            base: expected.tablet,
            target: build.target.tablet,
        };
        let result = (|| loop {
            match self.step_index_build(id, &mut check, &mut project)? {
                IndexBuildProgress::Published => return Ok(()),
                IndexBuildProgress::Gone | IndexBuildProgress::Cancelling => {
                    return Err(Error::IndexBuildCancelled.into());
                }
                IndexBuildProgress::More => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        })();
        if result.is_err() && !suspending() && self.cancel_index_build(id).is_ok() {
            // A source writer can defer cleanup. Maintenance retries canceled jobs.
            let _ = self.clean_cancelled_index_build(id.base, id.target);
        }
        result
    }

    /// Notify the running service once a new cancellation intent is committed.
    pub fn notify_index_cancellations(
        &self,
        notify: impl Fn(IndexBuildId) + Send + Sync + 'static,
    ) -> Result<(), Error> {
        self.index_cancel_notifier.set(Box::new(notify)).map_err(|_| Error::InvalidCatalog)
    }

    pub fn index_build_jobs(&self) -> Result<Vec<IndexBuildJob>, Error> {
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let catalog = self
            .tablets
            .pin_read(TABLET, &snapshot)
            .map_err(Error::Tablet)?;
        let rows = catalog
            .scan(ScanRange {
                lower: std::ops::Bound::Included(&[KEY_TAG]),
                upper: Excluded(&[KEY_TAG + 1]),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        rows.map(|row| {
            let (key, row) = row.map_err(Error::Tablet)?;
            let base = decode_tablet(&key[1..])?;
            let build = Build::decode(base, &row.value)?;
            Ok(IndexBuildJob {
                id: IndexBuildId {
                    base,
                    target: build.target.tablet,
                },
                cancelled: build.cancelled,
            })
        })
        .collect()
    }

    pub fn index_build_source(&self, id: IndexBuildId) -> Result<Option<IndexBuildSource>, Error> {
        let Some((build, _)) = self.pending_index_build(id.base)? else {
            return Ok(None);
        };
        if build.target.tablet != id.target || build.cancelled {
            return Ok(None);
        }
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let catalog = self
            .tablets
            .pin_read(TABLET, &snapshot)
            .map_err(Error::Tablet)?;
        let Some(data) = row_image(&catalog, &build.table_key)? else {
            return Ok(None);
        };
        let table = Table::decode(&data)?;
        if table.tablet != id.base || table.building != Some(id.target) {
            return Ok(None);
        }
        let definition = IndexDefinition {
            column: build.target.column,
            name: build.target.name,
            kind: build.target.kind,
        };
        Ok(Some(IndexBuildSource { table, definition }))
    }

    pub fn cancel_index_build(&self, id: IndexBuildId) -> Result<bool, Error> {
        loop {
            match self.request_index_build_cancel(id.base, id.target) {
                Err(Error::Transaction(transaction::Error::Conflict)) => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                result => return result,
            }
        }
    }

    pub fn step_index_build<E: From<Error>>(
        &self,
        id: IndexBuildId,
        check: &mut impl FnMut() -> Result<(), E>,
        project: &mut impl FnMut(
            &[u8],
            Option<&[u8]>,
            Option<&[u8]>,
            &mut super::IndexBuildWrite<'_, E>,
        ) -> Result<(), E>,
    ) -> Result<IndexBuildProgress, E> {
        check()?;
        let Some((build, _)) = self.pending_index_build(id.base)? else {
            return Ok(IndexBuildProgress::Gone);
        };
        if build.target.tablet != id.target {
            return Ok(IndexBuildProgress::Gone);
        }
        if build.cancelled {
            match self.clean_cancelled_index_build(id.base, id.target) {
                Err(Error::Transaction(transaction::Error::Conflict)) => {
                    return Ok(IndexBuildProgress::Cancelling)
                }
                result => result?,
            }
            return Ok(IndexBuildProgress::Gone);
        }
        if build.phase == Phase::Ready {
            match self.try_publish_index(id.base, id.target, check, project)? {
                Publish::Done => return Ok(IndexBuildProgress::Published),
                Publish::Retry => (),
                Publish::Reconcile => match self.seal_index_changes(id.base, id.target) {
                    Err(Error::Transaction(transaction::Error::Conflict)) => (),
                    result => result?,
                },
            }
        } else {
            let batch = NonZeroUsize::new(64).unwrap();
            self.backfill_index_page(id.base, id.target, batch, check, project)?;
        }
        Ok(IndexBuildProgress::More)
    }

    fn try_index_ddl(&self) -> Result<std::sync::MutexGuard<'_, ()>, Error> {
        self.ddl.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => Error::Transaction(transaction::Error::Conflict),
            std::sync::TryLockError::Poisoned(_) => Error::InvalidCatalog,
        })
    }

    /// Commit an unpublished target and its source snapshot together.
    fn begin_index_build(
        &self,
        name: TableName<'_>,
        expected: &Table,
        definition: &IndexDefinition,
    ) -> Result<Build, Error> {
        definition.validate()?;
        if !matches!(definition.kind, IndexKind::Fulltext { .. }) {
            return Err(Error::InvalidCatalog);
        }
        let table_key = name.key()?;
        let _guard = self.try_index_ddl()?;
        let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let before = self
            .table_record(&current, name)?
            .ok_or(Error::TableNotFound)?;
        let mut table = Table::decode(&before)?;
        // Index publication and cancellation advance the write revision.
        // A queued build can still use its bound projector if the base tablet
        // and its row definition have stayed the same.
        if table.tablet != expected.tablet || table.definition != expected.definition {
            return Err(Error::Transaction(transaction::Error::StaleSchema));
        }
        if table
            .indexes
            .iter()
            .any(|index| index.name.eq_ignore_ascii_case(&definition.name))
        {
            return Err(Error::IndexExists);
        }
        if table.user_index_count() >= super::MAX_INDEXES_PER_TABLE {
            return Err(Error::TooManyIndexes);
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
            table.stage_write_revision(&self.engine, &tx, revision)?;
            let roots = self.stage_create_tablets(&tx, 1)?;
            let target = Index {
                tablet: roots[0],
                column: definition.column,
                name: definition.name.clone(),
                kind: definition.kind.clone(),
            };
            let source_id = NonZeroU64::new(tx.id().0).ok_or(Error::InvalidCatalog)?;
            let build = Build {
                revision,
                table_key,
                target,
                capture: roots[1],
                snapshot: SnapshotId(source_id),
                phase: Phase::Baseline { after: None },
                cancelled: false,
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
            Ok((build, roots[1]))
        })();
        self.finish_new_capture(&tx, staged)
    }

    fn finish_new_capture<T>(
        &self,
        tx: &Transaction,
        staged: Result<(T, TabletId), Error>,
    ) -> Result<T, Error> {
        let mut registered = None;
        let staged = staged.and_then(|(result, tablet)| {
            self.capture_attempts
                .lock()
                .map_err(|_| Error::InvalidCatalog)?
                .insert(tablet, 0);
            registered = Some(tablet);
            Ok(result)
        });
        let result = self.finish_catalog(tx, staged);
        if let (Err(_), Some(tablet)) = (&result, registered) {
            self.forget_capture(tablet);
        }
        result
    }

    fn forget_capture(&self, tablet: TabletId) {
        if let Ok(mut captures) = self.capture_attempts.lock() {
            captures.remove(&tablet);
        }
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

    fn lock_pending_build(
        &self,
        tx: &Transaction,
        base: TabletId,
    ) -> Result<Option<(Build, Arc<[u8]>)>, Error> {
        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let lock = self
            .engine
            .lock_statement_batch(tx, &statement, TABLET, &[&build_key(base)]);
        let end = self.engine.end_statement(tx, &statement, lock.is_err());
        lock.map_err(|error| Error::Transaction(match error {
            // A cancellation decision can land between opening this statement
            // and reserving the key. Read the intent from a new step.
            transaction::Error::StaleWrite => transaction::Error::Conflict,
            error => error,
        }))?;
        end.map_err(Error::Transaction)?;
        self.pending_index_build(base)
    }

    fn running_index_build(&self, base: TabletId, target: TabletId) -> Result<(Build, Arc<[u8]>), Error> {
        self.pending_index_build(base)?
            .filter(|(build, _)| build.target.tablet == target && !build.cancelled)
            .ok_or(Error::IndexBuildCancelled)
    }

    fn verify_running_build(
        &self,
        tx: &Transaction,
        base: TabletId,
        target: TabletId,
        before: &[u8],
    ) -> Result<bool, Error> {
        let locked = match self.lock_pending_build(tx, base) {
            Err(Error::Transaction(transaction::Error::Conflict)) => return Ok(false),
            result => result?,
        };
        let (build, current) = locked.ok_or(Error::IndexBuildCancelled)?;
        if build.target.tablet != target || build.cancelled {
            return Err(Error::IndexBuildCancelled);
        }
        Ok(before == current.as_ref())
    }

    pub(super) fn cancel_index_by_name(
        &self,
        table: TableName<'_>,
        name: &[u8],
    ) -> Result<bool, Error> {
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let Some(table) = self.find_table(&snapshot, table)? else {
            return Ok(false);
        };
        let Some(target) = table.building else {
            return Ok(false);
        };
        let Some((build, _)) = self.pending_index_build(table.tablet)? else {
            return Ok(false);
        };
        if build.target.tablet != target || !build.target.name.eq_ignore_ascii_case(name) {
            return Ok(false);
        }
        let id = IndexBuildId {
            base: table.tablet,
            target,
        };
        if !self.cancel_index_build(id)? {
            return Ok(false);
        }
        match self.clean_cancelled_index_build(id.base, id.target) {
            Err(Error::Transaction(transaction::Error::Conflict)) => (),
            result => result?,
        }
        Ok(true)
    }

    fn request_index_build_cancel(&self, base: TabletId, target: TabletId) -> Result<bool, Error> {
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let Some((mut build, before)) = self.lock_pending_build(&tx, base)? else {
                return Ok(None);
            };
            if build.target.tablet != target {
                return Ok(None);
            }
            if build.cancelled {
                return Ok(Some(false));
            }
            build.cancelled = true;
            self.change_catalog_record(
                &tx,
                &build_key(base),
                Some(&before),
                Some(&build.encode()),
            )?;
            Ok(Some(true))
        })();
        let changed = self.finish_catalog::<_, Error>(&tx, staged)?;
        if changed == Some(true) {
            if let Some(notify) = self.index_cancel_notifier.get() {
                notify(IndexBuildId { base, target });
            }
        }
        Ok(changed.is_some())
    }

    fn clean_cancelled_index_build(&self, base: TabletId, target: TabletId) -> Result<(), Error> {
        let _guard = self.try_index_ddl()?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let Some((build, before)) = self.lock_pending_build(&tx, base)? else {
                return Ok(None);
            };
            if build.target.tablet != target || !build.cancelled {
                return Ok(None);
            }
            let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
            let catalog = self
                .tablets
                .pin_read(TABLET, &current)
                .map_err(Error::Tablet)?;
            let original = row_image(&catalog, &build.table_key)?.ok_or(Error::InvalidCatalog)?;
            let mut table = Table::decode(&original)?;
            if table.tablet != base
                || table.building != Some(target)
                || table.revision != build.revision
            {
                return Err(Error::InvalidCatalog);
            }
            table.revision = table.next_revision()?;
            table.building = None;
            table.stage_write_revision(&self.engine, &tx, table.revision)?;
            let mut retired = vec![target, build.capture];
            if let Phase::Reconcile {
                sealed, through, ..
            } = build.phase
            {
                retired.push(sealed);
                self.engine
                    .stage_release_snapshot(&tx, through)
                    .map_err(Error::Transaction)?;
            }
            self.engine
                .stage_tablet_removal(&tx, &retired)
                .map_err(Error::Transaction)?;
            self.engine
                .stage_release_snapshot(&tx, build.snapshot)
                .map_err(Error::Transaction)?;
            self.change_catalog_record(
                &tx,
                &build.table_key,
                Some(&original),
                Some(&table.encode()),
            )?;
            self.change_catalog_record(&tx, &build_key(base), Some(&before), None)?;
            Ok(Some(build.capture))
        })();
        if let Some(capture) = self.finish_catalog(&tx, staged)? {
            self.forget_capture(capture);
        }
        Ok(())
    }

    pub(crate) fn capture_index_change(
        &self,
        tx: &Transaction,
        statement: &Statement,
        capture: IndexCapture,
        primary: &[u8],
    ) -> Result<(), Error> {
        // The base write already enrolled this transaction. The capture tablet
        // cannot rotate until its source writers have finished.
        let (build, _) = self
            .pending_index_build(capture.base)?
            .ok_or(Error::InvalidCatalog)?;
        if build.target.tablet != capture.target {
            return Err(Error::InvalidCatalog);
        }
        if build.cancelled {
            return Ok(());
        }
        let length = primary.len() + if capture.partition.is_some() { 2 } else { 0 };
        let length = u32::try_from(length).map_err(|_| Error::InvalidCatalog)?;
        let mut marker = Vec::with_capacity(4 + length as usize + 8);
        marker.extend_from_slice(&length.to_be_bytes());
        if let Some(partition) = capture.partition {
            marker.extend_from_slice(&partition.to_be_bytes());
        }
        marker.extend_from_slice(primary);
        // Group markers by tablet and row key, with a distinct marker per transaction.
        marker.extend_from_slice(&tx.id().0.to_be_bytes());
        if let Some(attempts) = self
            .capture_attempts
            .lock()
            .map_err(|_| Error::InvalidCatalog)?
            .get_mut(&build.capture)
        {
            *attempts = attempts.saturating_add(1);
        }
        self.engine
            .write_statement_batch(tx, statement, build.capture, &[Mutation::put(&marker, b"")])
            .map_err(Error::Transaction)
    }

    /// Exclude writers just long enough to seal a fixed set of changes.
    fn seal_index_changes(&self, base: TabletId, target: TabletId) -> Result<(), Error> {
        let _guard = self.try_index_ddl()?;
        let (mut build, record) = self.running_index_build(base, target)?;
        if build.phase != Phase::Ready {
            return Err(Error::InvalidCatalog);
        }
        let previous_capture = build.capture;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let (table, _) = self.index_build_table(&build, base, &snapshot)?;
        let sources = table.base_tablets().collect::<Vec<_>>();
        drop(snapshot);
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            self.engine
                .reserve_tablet_writes(&tx, &sources)
                .map_err(Error::Transaction)?;
            if !self.verify_running_build(&tx, base, target, &record)? {
                return Err(Error::Transaction(transaction::Error::Conflict));
            }
            let next_capture = self.stage_create_tablet(&tx)?;
            let through = SnapshotId(NonZeroU64::new(tx.id().0).ok_or(Error::InvalidCatalog)?);
            self.engine
                .stage_hold_snapshot(&tx, through)
                .map_err(Error::Transaction)?;
            build.phase = Phase::Reconcile {
                sealed: build.capture,
                through,
                after: None,
            };
            build.capture = next_capture;
            self.change_catalog_record(
                &tx,
                &build_key(base),
                Some(&record),
                Some(&build.encode()),
            )?;
            Ok(((), next_capture))
        })();
        self.finish_new_capture(&tx, staged)?;
        self.forget_capture(previous_capture);
        Ok(())
    }

    /// Publish with a small tail. A larger or unknown capture is sealed and
    /// reconciled outside the writer reservation.
    fn try_publish_index<E: From<Error>>(
        &self,
        base: TabletId,
        target: TabletId,
        check: &mut impl FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<Publish, E> {
        let _guard = match self.try_index_ddl() {
            Err(Error::Transaction(transaction::Error::Conflict)) => return Ok(Publish::Retry),
            result => result?,
        };
        let (build, record) = self.running_index_build(base, target)?;
        if build.phase != Phase::Ready {
            return Err(Error::InvalidCatalog.into());
        }
        check()?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let (mut table, before) = self.index_build_table(&build, base, &snapshot)?;
        let sources = table.base_tablets().collect::<Vec<_>>();
        drop(snapshot);
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged: Result<Publish, E> = (|| {
            match self.engine.reserve_tablet_writes(&tx, &sources) {
                Err(transaction::Error::Conflict) => return Ok(Publish::Retry),
                result => result.map_err(Error::Transaction)?,
            }
            if !self
                .capture_attempts
                .lock()
                .map_err(|_| Error::InvalidCatalog)?
                .get(&build.capture)
                .is_some_and(|attempts| *attempts <= MAX_CUTOVER_MARKERS)
            {
                return Ok(Publish::Reconcile);
            }
            let applied = self
                .engine
                .open_held_snapshot(build.snapshot)
                .map_err(Error::Transaction)?
                .ok_or(Error::InvalidCatalog)?;
            let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
            let mut images = BuildImages::new(&self.tablets, &sources, &applied, &current);
            let capture = self
                .tablets
                .pin_read(build.capture, &current)
                .map_err(Error::Tablet)?;
            if !self.stage_index_tail(&tx, &build.target, &mut images, &capture, check, project)? {
                return Ok(Publish::Reconcile);
            }

            if !self.verify_running_build(&tx, base, target, &record)? {
                return Ok(Publish::Retry);
            }
            table.revision = table.next_revision()?;
            table.building = None;
            table.indexes.push(build.target);
            table.stage_write_revision(&self.engine, &tx, table.revision)?;
            self.engine
                .stage_tablet_removal(&tx, &[build.capture])
                .map_err(Error::Transaction)?;
            self.engine
                .stage_release_snapshot(&tx, build.snapshot)
                .map_err(Error::Transaction)?;
            self.change_catalog_record(
                &tx,
                &build.table_key,
                Some(&before),
                Some(&table.encode()),
            )?;
            self.change_catalog_record(&tx, &build_key(base), Some(&record), None)?;
            check()?;
            Ok(Publish::Done)
        })();
        if let Ok(Publish::Retry | Publish::Reconcile) = staged {
            self.engine.abort(&tx).map_err(Error::Transaction)?;
            return staged;
        }
        let published = self.finish_catalog(&tx, staged)?;
        self.forget_capture(build.capture);
        Ok(published)
    }

    fn stage_index_tail<E: From<Error>>(
        &self,
        tx: &Transaction,
        target: &Index,
        images: &mut BuildImages<'_>,
        capture: &TabletRead,
        check: &mut impl FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<bool, E> {
        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let result: Result<_, E> = (|| {
            let markers = capture
                .scan(ScanRange {
                    lower: Unbounded,
                    upper: Unbounded,
                    reverse: false,
                    limit: MAX_CUTOVER_MARKERS + 1,
                })
                .map_err(Error::Tablet)?;
            let mut previous = None;
            let mut source_bytes = 0_usize;
            let mut index_bytes = 0_usize;
            for (position, row) in markers.enumerate() {
                check()?;
                if position == MAX_CUTOVER_MARKERS {
                    return Ok(false);
                }
                let (marker, _) = row.map_err(Error::Tablet)?;
                let location = marker_primary(&marker)?;
                if previous.as_deref() == Some(location) {
                    continue;
                }
                let (primary, before, after) = images.at(location)?;
                source_bytes = source_bytes
                    .saturating_add(before.as_deref().map_or(0, <[u8]>::len))
                    .saturating_add(after.as_deref().map_or(0, <[u8]>::len));
                if source_bytes > MAX_CUTOVER_BYTES {
                    return Ok(false);
                }
                let result = project(
                    primary,
                    before.as_deref(),
                    after.as_deref(),
                    &mut |mutation| {
                        index_bytes = index_bytes
                            .saturating_add(mutation.key().len())
                            .saturating_add(mutation.full_value().map_or(0, <[u8]>::len));
                        if index_bytes > MAX_CUTOVER_BYTES {
                            return Err(Error::Transaction(transaction::Error::Conflict).into());
                        }
                        self.write_backfill_mutation(tx, &statement, target, mutation)
                            .map_err(E::from)
                    },
                );
                if index_bytes > MAX_CUTOVER_BYTES {
                    return Ok(false);
                }
                result?;
                previous = Some(location.to_vec());
            }
            Ok(true)
        })();
        let end = self
            .engine
            .end_statement(tx, &statement, !matches!(result, Ok(true)));
        let within_budget = result?;
        end.map_err(Error::Transaction)?;
        Ok(within_budget)
    }

    fn index_build_table(
        &self,
        build: &Build,
        base: TabletId,
        snapshot: &Snapshot,
    ) -> Result<(Table, Arc<[u8]>), Error> {
        let catalog = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        let bytes = row_image(&catalog, &build.table_key)?.ok_or(Error::InvalidCatalog)?;
        let table = Table::decode(&bytes)?;
        if table.tablet != base || table.building != Some(build.target.tablet)
            || table.revision != build.revision
        {
            return Err(Error::Transaction(transaction::Error::StaleSchema));
        }
        Ok((table, bytes))
    }

    /// Commit one page of baseline or captured keys with its exclusive cursor.
    fn backfill_index_page<E: From<Error>>(
        &self,
        base: TabletId,
        target: TabletId,
        page: NonZeroUsize,
        check: &mut impl FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<bool, E> {
        let _guard = match self.try_index_ddl() {
            Err(Error::Transaction(transaction::Error::Conflict)) => return Ok(false),
            result => result?,
        };
        let (mut build, record) = self.running_index_build(base, target)?;
        let held = self
            .engine
            .open_held_snapshot(build.snapshot)
            .map_err(Error::Transaction)?
            .ok_or(Error::InvalidCatalog)?;
        let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let (table, _) = self.index_build_table(&build, base, &current)?;
        let sources = table.base_tablets().collect::<Vec<_>>();
        drop(current);
        let partitioned = sources.len() > 1;
        let (ordinal, cursor, later, scanner) = match &build.phase {
            Phase::Ready => return Ok(true),
            Phase::Baseline { after } => {
                let (ordinal, cursor) = decode_baseline_cursor(after.as_deref(), partitioned)?;
                let source = *sources.get(ordinal).ok_or(Error::InvalidCatalog)?;
                let read = self.tablets.pin_read(source, &held).map_err(Error::Tablet)?;
                (ordinal, cursor, None, read)
            }
            Phase::Reconcile {
                sealed,
                through,
                after,
            } => {
                let later = self
                    .engine
                    .open_held_snapshot(*through)
                    .map_err(Error::Transaction)?
                    .ok_or(Error::InvalidCatalog)?;
                let markers = self.tablets.pin_read(*sealed, &later).map_err(Error::Tablet)?;
                (0, after.as_deref(), Some(later), markers)
            }
        };
        let mut images = later.as_ref()
            .map(|later| BuildImages::new(&self.tablets, &sources, &held, later));
        let mut rows = scanner
            .scan(ScanRange {
                lower: cursor.map_or(Unbounded, Excluded),
                upper: Unbounded,
                reverse: false,
                limit: page.get().saturating_add(1),
            })
            .map_err(Error::Tablet)?;

        let last = cursor.map(<[u8]>::to_vec);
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
                let mut last = last;
                let mut write = |mutation: Mutation<'_>| {
                    self.write_backfill_mutation(&tx, &statement, &build.target, mutation)
                        .map_err(E::from)
                };
                for row in rows.by_ref().take(page.get()) {
                    check()?;
                    let (key, row) = row.map_err(Error::Tablet)?;
                    if let Some(images) = &mut images {
                        let location = marker_primary(&key)?;
                        // A page can end within the group for one row.
                        if last.as_deref().map(marker_primary).transpose()? != Some(location) {
                            let (primary, before, after) = images.at(location)?;
                            project(primary, before.as_deref(), after.as_deref(), &mut write)?;
                        }
                    } else {
                        project(&key, None, Some(&row.value), &mut write)?;
                    }
                    last = Some(key.to_vec());
                }
                check()?;
                let more = rows.next().transpose().map_err(Error::Tablet)?.is_some();
                let next = if images.is_some() || !partitioned {
                    if more { last } else { None }
                } else if more {
                    Some(encode_baseline_cursor(ordinal, last.as_deref()))
                } else if ordinal + 1 < sources.len() {
                    Some(encode_baseline_cursor(ordinal + 1, None))
                } else {
                    None
                };
                Ok(next)
            })();
            let end = self.engine.end_statement(&tx, &statement, result.is_err());
            let next = result?;
            end.map_err(Error::Transaction)?;
            if !self.verify_running_build(&tx, base, target, &record)? {
                return Ok(None);
            }

            let done = next.is_none();
            if let Some(next) = next {
                match &mut build.phase {
                    Phase::Baseline { after } | Phase::Reconcile { after, .. } => *after = Some(next),
                    Phase::Ready => return Err(Error::InvalidCatalog.into()),
                }
            } else if let Phase::Reconcile {
                sealed, through, ..
            } = std::mem::replace(&mut build.phase, Phase::Ready)
            {
                self.engine
                    .stage_tablet_removal(&tx, &[sealed])
                    .map_err(Error::Transaction)?;
                self.engine
                    .stage_release_snapshot(&tx, build.snapshot)
                    .map_err(Error::Transaction)?;
                build.snapshot = through;
            }
            self.change_catalog_record(
                &tx,
                &build_key(base),
                Some(&record),
                Some(&build.encode()),
            )?;
            Ok(Some(done))
        })();
        if matches!(staged, Ok(None)) {
            // The staged postings and cursor must be retried together.
            self.engine.abort(&tx).map_err(Error::Transaction)?;
            return Ok(false);
        }
        self.finish_catalog(&tx, staged).map(Option::unwrap_or_default)
    }
}

// Legacy cursors contain the row key. A partitioned baseline also records
// the leaf ordinal and distinguishes starting a new leaf from resuming a key.
fn decode_baseline_cursor(after: Option<&[u8]>, partitioned: bool) -> Result<(usize, Option<&[u8]>), Error> {
    let Some(after) = after else { return Ok((0, None)); };
    if !partitioned {
        return Ok((0, Some(after)));
    }
    let (ordinal, tail) = after.split_first_chunk().ok_or(Error::InvalidCatalog)?;
    let primary = match tail {
        [0] => None,
        [1, primary @ ..] => Some(primary),
        _ => return Err(Error::InvalidCatalog),
    };
    Ok((usize::from(u16::from_be_bytes(*ordinal)), primary))
}

fn encode_baseline_cursor(ordinal: usize, primary: Option<&[u8]>) -> Vec<u8> {
    let mut cursor = Vec::from((ordinal as u16).to_be_bytes());
    cursor.push(u8::from(primary.is_some()));
    if let Some(primary) = primary {
        cursor.extend_from_slice(primary);
    }
    cursor
}

struct BuildPointRead<'a> {
    snapshot: &'a Snapshot,
    pinned: Option<(TabletId, TabletRead)>,
}

impl BuildPointRead<'_> {
    fn get(&mut self, store: &TabletStore, tablet: TabletId, primary: &[u8]) -> Result<Option<Arc<[u8]>>, Error> {
        if let Some((pinned, read)) = &self.pinned {
            if *pinned == tablet {
                return row_image(read, primary);
            }
        }
        let read = store.pin_read(tablet, self.snapshot).map_err(Error::Tablet)?;
        let image = row_image(&read, primary)?;
        self.pinned = Some((tablet, read));
        Ok(image)
    }
}

struct BuildImages<'a> {
    store: &'a TabletStore,
    sources: &'a [TabletId],
    before: BuildPointRead<'a>,
    after: BuildPointRead<'a>,
}

impl<'a> BuildImages<'a> {
    fn new(store: &'a TabletStore, sources: &'a [TabletId], before: &'a Snapshot, after: &'a Snapshot) -> Self {
        Self {
            store,
            sources,
            before: BuildPointRead { snapshot: before, pinned: None },
            after: BuildPointRead { snapshot: after, pinned: None },
        }
    }

    fn at<'key>(&mut self, location: &'key [u8]) -> Result<(&'key [u8], Option<Arc<[u8]>>, Option<Arc<[u8]>>), Error> {
        let (ordinal, primary) = if self.sources.len() > 1 {
            let (ordinal, key) = location.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            (usize::from(u16::from_be_bytes(*ordinal)), key)
        } else {
            (0, location)
        };
        let tablet = *self.sources.get(ordinal).ok_or(Error::InvalidCatalog)?;
        Ok((
            primary,
            self.before.get(self.store, tablet, primary)?,
            self.after.get(self.store, tablet, primary)?,
        ))
    }
}

fn row_image(read: &TabletRead, key: &[u8]) -> Result<Option<Arc<[u8]>>, Error> {
    Ok(read
        .get_many(&[key])
        .map_err(Error::Tablet)?
        .pop()
        .flatten()
        .map(|row| row.value))
}

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
