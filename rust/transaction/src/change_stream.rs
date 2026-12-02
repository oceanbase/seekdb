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
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
};

use wal::{Cursor, EntryPosition, Next, ReadRetention, Stream};

use crate::{
    log::{self, Decoded},
    txn::{Decision, insert_range, range_contains},
    Dml, Engine, Error, Mutation, Result, RowData, Snapshot, Statement, TabletId,
    Transaction, TxId,
};

/// Resume positions for one WAL stream. Persist with the consumer's effects.
/// Keep replay_lsn retained while the reader is offline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangeCheckpoint {
    pub replay_lsn: u64,
    pub delivered_through_lsn: u64,
    /// Published catalog version immediately before the next delivery.
    pub catalog_version: u64,
}

/// The consumer's checkpoint row in a destination tablet managed by the Rust
/// transaction engine. Reserve this key for one source cursor and retain its
/// value when freezing or compacting the destination.
#[derive(Clone, Copy, Debug)]
pub struct ChangeCheckpointKey<'a> {
    pub tablet: TabletId,
    pub key: &'a [u8],
}

impl ChangeCheckpointKey<'_> {
    pub fn load(self, snapshot: &Snapshot) -> Result<Option<ChangeCheckpoint>> {
        let rows = snapshot.reader().read_batch(snapshot, self.tablet, &[self.key])?;
        rows[0].as_deref().map(ChangeCheckpoint::decode).transpose()
    }

    /// Stage the proposed position alongside the destination effects. Roll
    /// back the statement if staging fails. Commit before acknowledging the
    /// source cursor. Reload the position if the commit outcome was uncertain.
    pub fn stage(
        self,
        engine: &Engine,
        tx: &Transaction,
        statement: &Statement,
        expected: ChangeCheckpoint,
        batch: &BatchCheckpoint,
    ) -> Result<()> {
        self.stage_position(engine, tx, statement, Some(expected), batch.position())
    }

    pub(crate) fn stage_position(
        self,
        engine: &Engine,
        tx: &Transaction,
        statement: &Statement,
        expected: Option<ChangeCheckpoint>,
        next: ChangeCheckpoint,
    ) -> Result<()> {
        if expected.is_some_and(|previous| {
            next.delivered_through_lsn < previous.delivered_through_lsn
                || next.catalog_version < previous.catalog_version
        }) {
            return Err(Error::InvalidCheckpoint);
        }

        let snapshot = engine.statement_snapshot(statement)?;
        if self.load(&snapshot)? != expected {
            return Err(Error::Conflict);
        }
        let mut value = [0; 24];
        value[..8].copy_from_slice(&next.replay_lsn.to_le_bytes());
        value[8..16].copy_from_slice(&next.delivered_through_lsn.to_le_bytes());
        value[16..].copy_from_slice(&next.catalog_version.to_le_bytes());
        engine.write_statement_batch(tx, statement, self.tablet, &[Mutation::put(self.key, &value)])
    }
}

impl ChangeCheckpoint {
    fn decode(data: &[u8]) -> Result<Self> {
        let (replay, data) = data.split_first_chunk::<8>().ok_or(Error::InvalidCheckpoint)?;
        let (delivered, catalog) = data.split_first_chunk::<8>().ok_or(Error::InvalidCheckpoint)?;
        let checkpoint = Self {
            replay_lsn: u64::from_le_bytes(*replay),
            delivered_through_lsn: u64::from_le_bytes(*delivered),
            catalog_version: u64::from_le_bytes(catalog.try_into().map_err(|_| Error::InvalidCheckpoint)?),
        };
        if checkpoint.replay_lsn > checkpoint.delivered_through_lsn {
            return Err(Error::InvalidCheckpoint);
        }
        Ok(checkpoint)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeCommit {
    pub transaction: TxId,
    pub version: u64,
    pub lsn: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangePoll {
    Ready(ChangeCommit),
    CaughtUp,
    Yielded,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ChangedRow {
    pub key: Vec<u8>,
    pub data: RowData<Vec<u8>>,
    pub dml: Option<Dml<Vec<u8>>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ChangeBatch {
    pub(crate) tablet: TabletId,
    pub(crate) rows: Vec<ChangedRow>,
}

enum RedoEntry {
    Batch(EntryPosition),
    Fragments(Vec<EntryPosition>),
}

struct PartialRedo {
    assembly: log::RedoAssembly,
    positions: Vec<EntryPosition>,
}

struct PendingChanges {
    first_lsn: u64,
    part: u64,
    sequence: u64,
    redo: Vec<RedoEntry>,
    partial_redo: Option<PartialRedo>,
    tablets: BTreeSet<TabletId>,
    undo: BTreeMap<u64, u64>,
}

impl PendingChanges {
    fn new(first_lsn: u64) -> Self {
        Self {
            first_lsn,
            part: 0,
            sequence: 0,
            redo: Vec::new(),
            partial_redo: None,
            tablets: BTreeSet::new(),
            undo: BTreeMap::new(),
        }
    }

    fn has_changes(&self) -> bool {
        self.sequence != 0 && self.undo.get(&0) != Some(&self.sequence)
    }
}

#[derive(Default)]
struct Pending {
    transactions: BTreeMap<TxId, PendingChanges>,
    first_records: BTreeSet<u64>,
}

impl Pending {
    fn remove(&mut self, id: TxId) -> Option<PendingChanges> {
        let changes = self.transactions.remove(&id)?;
        self.first_records.remove(&changes.first_lsn);
        Some(changes)
    }
}

enum Delivery {
    Commit(ChangeCommit, Arc<PendingChanges>),
    Schema(ChangeCommit, NonZeroU64),
}

impl Delivery {
    fn commit(&self) -> ChangeCommit {
        match self {
            Self::Commit(commit, _) | Self::Schema(commit, _) => *commit,
        }
    }
}

/// A committed transaction with an independent lease on its WAL redo.
///
/// Move this lease to a worker to read the same commit on each retry.
#[must_use]
pub struct CommittedChanges {
    wal: Stream,
    stream: Arc<()>,
    commit: ChangeCommit,
    changes: Arc<PendingChanges>,
    _retention: ReadRetention,
}

impl CommittedChanges {
    pub fn commit(&self) -> ChangeCommit {
        self.commit
    }

    pub fn first_lsn(&self) -> u64 {
        self.changes.first_lsn
    }

    /// Read the net changes of this commit. Typed DML keeps the first
    /// before-image and the last value or delete key. An insert followed by
    /// a delete vanishes. An untyped mutation makes the before-image unknown.
    pub fn net_changes(&self) -> Result<NetChanges> {
        let mut rows = BTreeMap::new();
        for batch in self.changes() {
            let ChangeBatch { tablet, rows: batch } = batch?;
            for ChangedRow { key, data, dml } in batch {
                use std::collections::btree_map::Entry;
                match rows.entry((tablet, key)) {
                    Entry::Vacant(row) => {
                        row.insert(NetRow { before: BeforeRow::from_dml(dml), data });
                    }
                    Entry::Occupied(mut row) => {
                        let row = row.get_mut();
                        if dml.is_none() {
                            row.before = BeforeRow::Unknown;
                        } else if !matches!(row.before, BeforeRow::Unknown)
                            && matches!(row.data, RowData::Value(_)) == matches!(dml, Some(Dml::Insert))
                        {
                            return Err(Error::InvalidLog);
                        }
                        row.data = data;
                    }
                }
            }
        }
        Ok(NetChanges { rows: rows.into_iter() })
    }

    fn changes(&self) -> impl Iterator<Item = Result<ChangeBatch>> + '_ {
        read_batches(&self.wal, self.commit, &self.changes)
    }
}

enum BeforeRow {
    Missing,
    Present(Vec<u8>),
    Unknown,
}

impl BeforeRow {
    fn from_dml(dml: Option<Dml<Vec<u8>>>) -> Self {
        match dml {
            Some(Dml::Insert) => Self::Missing,
            Some(Dml::Update { before } | Dml::Delete { before }) => Self::Present(before),
            None => Self::Unknown,
        }
    }
}

struct NetRow {
    before: BeforeRow,
    data: RowData<Vec<u8>>,
}

/// Net changes of one commit ordered by tablet and canonical row key.
pub struct NetChanges {
    rows: std::collections::btree_map::IntoIter<(TabletId, Vec<u8>), NetRow>,
}

impl Iterator for NetChanges {
    type Item = (TabletId, ChangedRow);

    fn next(&mut self) -> Option<Self::Item> {
        for ((tablet, key), NetRow { before, data }) in self.rows.by_ref() {
            let dml = match (before, &data) {
                (BeforeRow::Missing, RowData::Delete(_)) => continue,
                (BeforeRow::Missing, RowData::Value(_)) => Some(Dml::Insert),
                (BeforeRow::Present(before), RowData::Value(_)) => Some(Dml::Update { before }),
                (BeforeRow::Present(before), RowData::Delete(_)) => Some(Dml::Delete { before }),
                (BeforeRow::Unknown, _) => None,
            };
            return Some((tablet, ChangedRow { key, data, dml }));
        }
        None
    }
}

/// A proposed durable position after the current commit.
#[must_use]
pub struct BatchCheckpoint {
    stream: Arc<()>,
    commit: ChangeCommit,
    position: ChangeCheckpoint,
    _retention: ReadRetention,
}

impl BatchCheckpoint {
    pub fn position(&self) -> ChangeCheckpoint {
        self.position
    }

    pub fn covers_only(&self, changes: &CommittedChanges) -> bool {
        self.commit == changes.commit && Arc::ptr_eq(&self.stream, &changes.stream)
    }
}

/// A native, WAL-backed cursor for ordered transaction changes.
pub struct ChangeStream {
    wal: Stream,
    cursor: Cursor,
    retention: ReadRetention,
    retained_lsn: u64,
    scanned_through_lsn: u64,
    resume: ChangeCheckpoint,
    catalog_version: u64,
    catalog_only: bool,
    pending: Pending,
    delivery: Option<Delivery>,
    dispatch_identity: Arc<()>,
    failure: Option<Error>,
}

impl ChangeStream {
    /// Count undecided transactions whose observed redo touches the subscription.
    /// This is a diagnostic observation and does not constrain delivery of other commits.
    pub fn pending_row_transactions(&self, includes: impl Fn(TabletId) -> bool) -> usize {
        self.pending.transactions.values().filter(|changes| {
            changes.has_changes() && changes.tablets.iter().copied().any(&includes)
        }).count()
    }

    /// A fresh reader starts at the beginning of the WAL. Resumed readers use
    /// the checkpoint of the same stream. A missing prefix is an error.
    pub fn open(wal: Stream, checkpoint: ChangeCheckpoint) -> Result<Self> {
        let progress = wal.progress().map_err(Error::Wal)?;
        if checkpoint.replay_lsn > checkpoint.delivered_through_lsn
            || checkpoint.delivered_through_lsn > progress.end_lsn
        {
            return Err(Error::InvalidCheckpoint);
        }
        let retention = wal
            .retain_for_read(checkpoint.replay_lsn)
            .map_err(Error::Wal)?;
        Ok(Self {
            cursor: wal.cursor(checkpoint.replay_lsn, false),
            wal,
            retention,
            retained_lsn: checkpoint.replay_lsn,
            scanned_through_lsn: checkpoint.replay_lsn,
            resume: checkpoint,
            catalog_version: checkpoint.catalog_version,
            catalog_only: false,
            pending: Pending::default(),
            delivery: None,
            dispatch_identity: Arc::new(()),
            failure: None,
        })
    }

    /// Start catalog delivery at a retained entry boundary.
    pub fn open_catalog(wal: Stream, start_lsn: u64) -> Result<Self> {
        let checkpoint = ChangeCheckpoint {
            replay_lsn: start_lsn,
            delivered_through_lsn: start_lsn,
            catalog_version: 0,
        };
        let mut stream = Self::open(wal, checkpoint)?;
        stream.catalog_only = true;
        Ok(stream)
    }

    /// Catalog version in effect after the last scanned entry, including the
    /// current commit if it publishes a catalog change.
    pub fn catalog_version(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.catalog_version)
    }

    /// The end LSN and SCN of the last scanned entry, independent of acknowledgement.
    pub fn scanned_position(&self) -> (u64, u64) {
        (self.scanned_through_lsn, self.cursor.scn())
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn current_commit(&self) -> Option<ChangeCommit> {
        self.delivery.as_ref().map(Delivery::commit)
    }

    /// The caller supplies the completed shared replay frontier. Local tracked
    /// appends further limit what the cursor can observe.
    pub fn poll(&mut self, replayed_through: u64, budget: NonZeroUsize) -> Result<ChangePoll> {
        self.check_running()?;
        let result = self.poll_inner(replayed_through, budget);
        if let Err(error) = result {
            self.failure = Some(error);
        }
        result
    }

    fn poll_inner(&mut self, replayed_through: u64, budget: NonZeroUsize) -> Result<ChangePoll> {
        if let Some(delivery) = &self.delivery {
            return Ok(ChangePoll::Ready(delivery.commit()));
        }
        let frontier = self
            .wal
            .apply_progress()
            .map_err(Error::Wal)?
            .end_scn
            .min(replayed_through);
        let mut result = ChangePoll::Yielded;
        for _ in 0..budget.get() {
            if self.cursor.next(frontier).map_err(Error::Wal)? != Next::Entry {
                result = ChangePoll::CaughtUp;
                break;
            }
            let lsn = self.cursor.lsn();
            self.scanned_through_lsn = self.cursor.end_lsn();
            let payload = self.cursor.payload();
            let is_transaction = log::is_transaction_record(payload);
            let mut published_catalog = None;
            let delivery = if is_transaction && self.catalog_only {
                log::committed_schema_version(payload)?.map(|(transaction, version)| {
                    let commit = ChangeCommit { transaction, version: self.cursor.scn(), lsn };
                    published_catalog = Some(version);
                    Delivery::Schema(commit, version)
                })
            } else if is_transaction {
                let (id, part, event) = log::decode(payload)?;
                if lsn >= self.resume.delivered_through_lsn {
                    if let Decoded::CommitEffects(effects) = &event {
                        published_catalog = log::max_schema_version(effects);
                    }
                }
                let commit = ChangeCommit {
                    transaction: id,
                    version: self.cursor.scn(),
                    lsn,
                };
                record(
                    &mut self.pending,
                    commit,
                    part,
                    event,
                    self.resume.delivered_through_lsn,
                    self.cursor.entry_position().ok_or(Error::InvalidLog)?,
                )?
                .map(|changes| Delivery::Commit(commit, Arc::new(changes)))
            } else {
                None
            };
            if let Some(version) = published_catalog {
                self.catalog_version = self.catalog_version.max(version.get());
            }
            if let Some(delivery) = delivery {
                result = ChangePoll::Ready(delivery.commit());
                self.delivery = Some(delivery);
                break;
            }
        }
        Ok(result)
    }

    /// Tablets named by the current commit's redo. Rolled-back rows can
    /// still nominate a Tablet, and the row reader filters those rows.
    pub fn touched_tablets(&self) -> Result<impl ExactSizeIterator<Item = TabletId> + '_> {
        self.check_running()?;
        let Some(Delivery::Commit(_, changes)) = &self.delivery else {
            return Err(Error::InvalidHandle);
        };
        Ok(changes.tablets.iter().copied())
    }

    /// Lease the current commit for a worker. Acknowledge its checkpoint
    /// before polling for the next commit.
    pub fn dispatch_commit(&self, commit: ChangeCommit) -> Result<CommittedChanges> {
        self.check_running()?;
        let Some(Delivery::Commit(current, changes)) = &self.delivery else {
            return Err(Error::InvalidHandle);
        };
        if *current != commit {
            return Err(Error::InvalidHandle);
        }
        let retention = self
            .wal
            .retain_for_read(changes.first_lsn)
            .map_err(Error::Wal)?;
        Ok(CommittedChanges {
            wal: self.wal.clone(),
            stream: Arc::clone(&self.dispatch_identity),
            commit,
            changes: Arc::clone(changes),
            _retention: retention,
        })
    }

    /// The schema version on the catalog cursor's current delivery.
    pub fn schema_version(&self) -> Result<NonZeroU64> {
        self.check_running()?;
        match self.delivery {
            Some(Delivery::Schema(_, version)) => Ok(version),
            _ => Err(Error::InvalidHandle),
        }
    }

    /// Consume the catalog boundary after applying its schema version.
    pub fn acknowledge_catalog(&mut self, commit: ChangeCommit) -> Result<()> {
        self.check_running()?;
        if !matches!(self.delivery, Some(Delivery::Schema(current, _)) if current == commit) {
            return Err(Error::InvalidHandle);
        }
        self.retain_checkpoint(self.resume_position())?;
        self.delivery = None;
        Ok(())
    }

    /// Skip a commit with no destination effects. A later durable checkpoint
    /// releases the WAL prefix that covers it.
    pub fn skip(&mut self, commit: ChangeCommit) -> Result<()> {
        self.check_running()?;
        if !matches!(self.delivery, Some(Delivery::Commit(current, _)) if current == commit) {
            return Err(Error::InvalidHandle);
        }
        self.delivery = None;
        Ok(())
    }

    /// Propose the restart position after applying the current commit.
    pub fn checkpoint_after_batch(&self, commit: ChangeCommit) -> Result<BatchCheckpoint> {
        self.check_running()?;
        if !matches!(self.delivery, Some(Delivery::Commit(current, _)) if current == commit) {
            return Err(Error::InvalidHandle);
        }
        let position = self.resume_position();
        let retention = self.wal.retain_for_read(position.replay_lsn).map_err(Error::Wal)?;
        Ok(BatchCheckpoint {
            stream: Arc::clone(&self.dispatch_identity),
            commit,
            position,
            _retention: retention,
        })
    }

    /// Acknowledge the current commit once its effects and position are durable.
    pub fn acknowledge_batch(&mut self, checkpoint: &BatchCheckpoint) -> Result<()> {
        self.check_running()?;
        if !Arc::ptr_eq(&self.dispatch_identity, &checkpoint.stream)
            || !matches!(self.delivery, Some(Delivery::Commit(current, _)) if current == checkpoint.commit)
        {
            return Err(Error::InvalidHandle);
        }
        self.retain_checkpoint(checkpoint.position)?;
        self.delivery = None;
        Ok(())
    }

    /// The proposed scan position when delivery is idle.
    pub fn checkpoint(&self) -> Result<ChangeCheckpoint> {
        self.check_running()?;
        if self.delivery.is_some() {
            return Err(Error::InvalidHandle);
        }
        Ok(self.resume_position())
    }

    pub(crate) fn recyclable_scan_checkpoint(
        &self,
        previous: ChangeCheckpoint,
    ) -> Result<Option<ChangeCheckpoint>> {
        let next = self.checkpoint()?;
        Ok((next.replay_lsn / wal::BLOCK_SIZE > previous.replay_lsn / wal::BLOCK_SIZE)
            .then_some(next))
    }

    /// Release the previously retained prefix after persisting scan progress.
    /// A superseded proposal can be retried by persisting the current position.
    pub fn confirm_checkpoint(&mut self, checkpoint: ChangeCheckpoint) -> Result<()> {
        if self.checkpoint()? != checkpoint {
            return Err(Error::InvalidCheckpoint);
        }
        self.retain_checkpoint(checkpoint)
    }

    fn resume_position(&self) -> ChangeCheckpoint {
        let replay_lsn = self
            .pending
            .first_records
            .first()
            .copied()
            .unwrap_or(self.scanned_through_lsn);
        ChangeCheckpoint {
            replay_lsn,
            delivered_through_lsn: self.scanned_through_lsn.max(self.resume.delivered_through_lsn),
            catalog_version: self.catalog_version,
        }
    }

    fn check_running(&self) -> Result<()> {
        self.failure.map_or(Ok(()), Err)
    }

    fn retain_checkpoint(&mut self, checkpoint: ChangeCheckpoint) -> Result<()> {
        if checkpoint.replay_lsn != self.retained_lsn {
            let retention = self
                .wal
                .retain_for_read(checkpoint.replay_lsn)
                .map_err(Error::Wal)?;
            self.retention = retention;
            self.retained_lsn = checkpoint.replay_lsn;
        }
        Ok(())
    }
}

fn record(
    pending: &mut Pending,
    commit: ChangeCommit,
    part: u64,
    event: Decoded<'_>,
    delivered_through: u64,
    position: EntryPosition,
) -> Result<Option<PendingChanges>> {
    if matches!(event, Decoded::ReserveIds(_) | Decoded::FreezeBoundary | Decoded::HistoryFloor(_)) {
        return Ok(None);
    }
    let id = commit.transaction;
    let historical = commit.lsn < delivered_through;
    if !pending.transactions.contains_key(&id) && part != 1 {
        return if historical {
            Ok(None)
        } else {
            Err(Error::InvalidLog)
        };
    }
    let tx = pending.transactions.entry(id).or_insert_with(|| {
        pending.first_records.insert(commit.lsn);
        PendingChanges::new(commit.lsn)
    });
    if tx.part.checked_add(1) != Some(part) {
        return Err(Error::InvalidLog);
    }
    tx.part = part;
    if tx.partial_redo.is_some() && !matches!(event, Decoded::RedoChunk(_) | Decoded::Decision(Decision::Abort)) {
        return Err(Error::InvalidLog);
    }
    match event {
        Decoded::Redo { tablet, first, rows }
            if tx.sequence.checked_add(1) == Some(first) =>
        {
            tx.sequence = tx
                .sequence
                .checked_add(rows.len() as u64)
                .ok_or(Error::InvalidLog)?;
            tx.redo.push(RedoEntry::Batch(position));
            tx.tablets.insert(tablet);
        }
        Decoded::RedoChunk(chunk)
            if tx.sequence.checked_add(1) == Some(chunk.first) =>
        {
            if tx.partial_redo.is_none() {
                tx.partial_redo = Some(PartialRedo {
                    assembly: log::RedoAssembly::start(chunk)?, positions: Vec::new(),
                });
            }
            let partial = tx.partial_redo.as_mut().unwrap();
            partial.assembly.append(chunk)?;
            partial.positions.push(position);
            if chunk.is_last() {
                let complete = tx.partial_redo.take().unwrap();
                tx.redo.push(RedoEntry::Fragments(complete.positions));
                tx.sequence = chunk.first;
                tx.tablets.insert(chunk.tablet);
            }
        }
        Decoded::Undo { after, through }
            if after < through && through == tx.sequence =>
        {
            insert_range(&mut tx.undo, after, through);
        }
        Decoded::BranchUndo(ranges)
            if ranges.last().is_some_and(|range| range.through <= tx.sequence) =>
        {
            for range in ranges {
                insert_range(&mut tx.undo, range.after, range.through);
            }
        }
        Decoded::Decision(Decision::Abort) => {
            pending.remove(id);
        }
        Decoded::Decision(Decision::Commit) | Decoded::CommitEffects(_) => {
            let has_effects = matches!(event, Decoded::CommitEffects(_));
            let tx = pending.remove(id).ok_or(Error::InvalidLog)?;
            return Ok((!historical && (has_effects || tx.has_changes())).then_some(tx));
        }
        _ => return Err(Error::InvalidLog),
    }
    Ok(None)
}

fn read_batches<'a>(
    wal: &Stream,
    commit: ChangeCommit,
    changes: &'a PendingChanges,
) -> impl Iterator<Item = Result<ChangeBatch>> + 'a {
    let mut cursor = wal.cursor(commit.lsn, false);
    changes
        .redo
        .iter()
        .map(move |entry| read_batch(&mut cursor, entry, commit, changes))
        .filter(|batch| !matches!(batch, Ok(batch) if batch.rows.is_empty()))
}

fn read_batch(
    cursor: &mut Cursor, entry: &RedoEntry, commit: ChangeCommit, changes: &PendingChanges,
) -> Result<ChangeBatch> {
    let mut joined = Vec::new();
    let event = match entry {
        RedoEntry::Batch(position) => read_redo(cursor, *position, commit)?.1,
        RedoEntry::Fragments(positions) => read_fragments(cursor, positions, commit, &mut joined)?,
    };
    decode_batch(event, changes)
}

fn read_redo(
    cursor: &mut Cursor, position: EntryPosition, commit: ChangeCommit,
) -> Result<(u64, Decoded<'_>)> {
    cursor.seek_entry(position).map_err(Error::Wal)?;
    if cursor.scn() > commit.version {
        return Err(Error::InvalidLog);
    }
    let (id, part, event) = log::decode(cursor.payload())?;
    if id != commit.transaction {
        return Err(Error::InvalidLog);
    }
    Ok((part, event))
}

fn read_fragments<'a>(
    cursor: &mut Cursor, positions: &[EntryPosition], commit: ChangeCommit, bytes: &'a mut Vec<u8>,
) -> Result<Decoded<'a>> {
    let mut assembly = None;
    let mut first_part = 0u64;
    for (index, &position) in positions.iter().enumerate() {
        let (part, Decoded::RedoChunk(chunk)) = read_redo(cursor, position, commit)? else {
            return Err(Error::InvalidLog);
        };
        if index == 0 {
            assembly = Some(log::RedoAssembly::start(chunk)?);
            first_part = part;
        }
        if first_part.checked_add(index as u64) != Some(part) {
            return Err(Error::InvalidLog);
        }
        assembly.as_mut().unwrap().append(chunk)?;
        bytes.extend_from_slice(chunk.bytes);
        if chunk.is_last() && index + 1 == positions.len() {
            return log::decode_joined_redo(bytes, commit.transaction, first_part, chunk);
        }
    }
    Err(Error::InvalidLog)
}

fn decode_batch(event: Decoded<'_>, changes: &PendingChanges) -> Result<ChangeBatch> {
    let Decoded::Redo {
        tablet,
        first,
        rows,
    } = event
    else {
        return Err(Error::InvalidLog);
    };
    let rows = rows
        .into_iter()
        .enumerate()
        .filter_map(|(index, mutation)| {
            let sequence = first + index as u64;
            (!range_contains(&changes.undo, sequence)).then(|| ChangedRow {
                key: mutation.key.to_vec(),
                data: mutation.data.map(<[u8]>::to_vec),
                dml: mutation.dml.map(|dml| dml.map(<[u8]>::to_vec)),
            })
        })
        .collect();
    Ok(ChangeBatch { tablet, rows })
}
