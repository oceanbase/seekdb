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
    decode_bytes, decode_tablet, encode_bytes, Index, IndexBuildRows, IndexDefinition, IndexKind,
    Table, TableName, TABLET,
};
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
        lock.map_err(Error::Transaction)?;
        end.map_err(Error::Transaction)?;
        self.pending_index_build(base)
    }

    fn verify_running_build(
        &self,
        tx: &Transaction,
        base: TabletId,
        before: &[u8],
    ) -> Result<(), Error> {
        let (build, current) = self
            .lock_pending_build(tx, base)?
            .ok_or(Error::IndexNotFound)?;
        if build.cancelled {
            return Err(Error::IndexBuildCancelled);
        }
        if before != current.as_ref() {
            return Err(Error::Transaction(transaction::Error::Conflict));
        }
        Ok(())
    }

    fn request_index_build_cancel(&self, base: TabletId, target: TabletId) -> Result<(), Error> {
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let Some((mut build, before)) = self.lock_pending_build(&tx, base)? else {
                return Ok(());
            };
            if build.target.tablet != target || build.cancelled {
                return Ok(());
            }
            build.cancelled = true;
            self.change_catalog_record(&tx, &build_key(base), Some(&before), Some(&build.encode()))
        })();
        self.finish_catalog(&tx, staged)
    }

    fn clean_cancelled_index_build(&self, base: TabletId, target: TabletId) -> Result<(), Error> {
        let _guard = self.ddl.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => Error::Transaction(transaction::Error::Conflict),
            std::sync::TryLockError::Poisoned(_) => Error::InvalidCatalog,
        })?;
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
            self.engine
                .stage_write_schema(&tx, &[base], table.revision)
                .map_err(Error::Transaction)?;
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
        if build.cancelled {
            return Ok(());
        }
        let length = u32::try_from(primary.len()).map_err(|_| Error::InvalidCatalog)?;
        let mut marker = Vec::with_capacity(4 + primary.len() + 8);
        marker.extend_from_slice(&length.to_be_bytes());
        marker.extend_from_slice(primary);
        // Markers for one primary are adjacent, and separate transactions have separate keys.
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
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let (mut build, record) = self
            .pending_index_build(base)?
            .ok_or(Error::IndexNotFound)?;
        if build.cancelled {
            return Err(Error::IndexBuildCancelled.into());
        }
        if build.target.tablet != target || build.phase != Phase::Ready {
            return Err(Error::InvalidCatalog);
        }
        let previous_capture = build.capture;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            self.engine
                .reserve_tablet_writes(&tx, &[base])
                .map_err(Error::Transaction)?;
            self.verify_running_build(&tx, base, &record)?;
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
    ) -> Result<bool, E> {
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let (build, record) = self
            .pending_index_build(base)?
            .ok_or(Error::IndexNotFound)?;
        if build.cancelled {
            return Err(Error::IndexBuildCancelled.into());
        }
        if build.target.tablet != target || build.phase != Phase::Ready {
            return Err(Error::InvalidCatalog.into());
        }
        check()?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged: Result<bool, E> = (|| {
            self.engine
                .reserve_tablet_writes(&tx, &[base])
                .map_err(Error::Transaction)?;
            if !self
                .capture_attempts
                .lock()
                .map_err(|_| Error::InvalidCatalog)?
                .get(&build.capture)
                .is_some_and(|attempts| *attempts <= MAX_CUTOVER_MARKERS)
            {
                return Ok(false);
            }
            let applied = self
                .engine
                .open_held_snapshot(build.snapshot)
                .map_err(Error::Transaction)?
                .ok_or(Error::InvalidCatalog)?;
            let current = self.engine.snapshot(None).map_err(Error::Transaction)?;
            let catalog = self
                .tablets
                .pin_read(TABLET, &current)
                .map_err(Error::Tablet)?;
            let before = row_image(&catalog, &build.table_key)?.ok_or(Error::InvalidCatalog)?;
            let mut table = Table::decode(&before)?;
            if table.tablet != base
                || table.building != Some(target)
                || table.revision != build.revision
            {
                return Err(Error::Transaction(transaction::Error::StaleSchema).into());
            }
            let old = self
                .tablets
                .pin_read(base, &applied)
                .map_err(Error::Tablet)?;
            let new = self
                .tablets
                .pin_read(base, &current)
                .map_err(Error::Tablet)?;
            let capture = self
                .tablets
                .pin_read(build.capture, &current)
                .map_err(Error::Tablet)?;
            if !self.stage_index_tail(&tx, &build.target, &old, &new, &capture, check, project)? {
                return Ok(false);
            }

            self.verify_running_build(&tx, base, &record)?;
            table.revision = table.next_revision()?;
            table.building = None;
            table.indexes.push(build.target);
            self.engine
                .stage_write_schema(&tx, &[base], table.revision)
                .map_err(Error::Transaction)?;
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
            Ok(true)
        })();
        if matches!(staged, Ok(false)) {
            self.engine.abort(&tx).map_err(Error::Transaction)?;
            return Ok(false);
        }
        let published = self.finish_catalog(&tx, staged)?;
        self.forget_capture(build.capture);
        Ok(published)
    }

    fn stage_index_tail<E: From<Error>>(
        &self,
        tx: &Transaction,
        target: &Index,
        old: &TabletRead,
        new: &TabletRead,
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
                let primary = marker_primary(&marker)?;
                if previous.as_deref() == Some(primary) {
                    continue;
                }
                let before = row_image(old, primary)?;
                let after = row_image(new, primary)?;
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
                previous = Some(primary.to_vec());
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

    /// Commit one page of baseline or captured keys with its exclusive cursor.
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
        if build.cancelled {
            return Err(Error::IndexBuildCancelled.into());
        }
        if build.target.tablet != target {
            return Err(Error::InvalidCatalog.into());
        }
        let held = self
            .engine
            .open_held_snapshot(build.snapshot)
            .map_err(Error::Transaction)?
            .ok_or(Error::InvalidCatalog)?;
        let source = self.tablets.pin_read(base, &held).map_err(Error::Tablet)?;
        let (cursor, capture) = match &build.phase {
            Phase::Ready => return Ok(true),
            Phase::Baseline { after } => (after.as_deref(), None),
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
                let markers = self
                    .tablets
                    .pin_read(*sealed, &later)
                    .map_err(Error::Tablet)?;
                let images = self.tablets.pin_read(base, &later).map_err(Error::Tablet)?;
                (after.as_deref(), Some((markers, images)))
            }
        };
        let scan = capture.as_ref().map_or(&source, |(markers, _)| markers);
        let mut rows = scan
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
                    if let Some((_, later)) = &capture {
                        let primary = marker_primary(&key)?;
                        // Equal primaries are adjacent even when one page ends within a group.
                        if last.as_deref().map(marker_primary).transpose()? != Some(primary) {
                            let old = row_image(&source, primary)?;
                            let new = row_image(later, primary)?;
                            project(primary, old.as_deref(), new.as_deref(), &mut write)?;
                        }
                    } else {
                        project(&key, None, Some(&row.value), &mut write)?;
                    }
                    last = Some(key.to_vec());
                }
                check()?;
                let more = rows.next().transpose().map_err(Error::Tablet)?.is_some();
                Ok((last, more))
            })();
            let end = self.engine.end_statement(&tx, &statement, result.is_err());
            let (last, more) = result?;
            end.map_err(Error::Transaction)?;
            self.verify_running_build(&tx, base, &record)?;

            if more {
                match &mut build.phase {
                    Phase::Baseline { after } | Phase::Reconcile { after, .. } => *after = last,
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
            Ok(!more)
        })();
        self.finish_catalog(&tx, staged)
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
mod tests {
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
            .begin_index_build("docs".into(), table.write_target(), definition(b"retry"))
            .unwrap();

        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        let snapshot = engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "docs").unwrap().unwrap();
        drop(snapshot);
        instance
            .write_row::<Error>(
                &writer,
                &statement,
                table.row_write_target(),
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

        let replacement = instance
            .begin_index_build("docs".into(), table.write_target(), definition(b"retry"))
            .unwrap();
        assert_ne!(replacement.target.tablet, task.target.tablet);
        instance
            .clean_cancelled_index_build(base, task.target.tablet)
            .unwrap();
        let (pending, _) = instance.pending_index_build(base).unwrap().unwrap();
        assert_eq!(pending.target.tablet, replacement.target.tablet);
        assert!(!pending.cancelled);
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
        verify_recovered_reconciliation(
            instance,
            directory.path(),
            base.tablet,
            build.target.tablet,
        );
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
        assert!(!instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap());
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
        assert!(!instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap());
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
        assert!(instance
            .try_publish_index(base, target, &mut || Ok(()), &mut copy_image)
            .unwrap());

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
}
