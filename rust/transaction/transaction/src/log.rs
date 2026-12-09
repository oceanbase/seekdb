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

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};

use wal::MAX_LOG_BODY_SIZE;

use crate::{txn::Decision, Dml, Error, Mutation, Result, RowData, TabletId, TxId};

const MAGIC: [u8; 4] = *b"TXN2";
// ObLogBaseHeader consists of the version, service type, replay flags, and
// replay hint in big-endian order. A common hint keeps these records ordered
// in one replay queue. Barriers on other services still apply.
const LOG_BASE_HEADER: [u8; 16] = [
    0, 1, // version
    0, 64, // RUST_TRANS_SERVICE_LOG_BASE_TYPE
    0, 0, 0, 0, // replay flags
    0, 0, 0, 0, 0, 0, 0, 0, // replay hint
];
const PRE_REPLAY_BARRIER_HEADER: [u8; 16] = {
    let mut header = LOG_BASE_HEADER;
    header[4] = 1 << 6; // NEED_PRE_REPLAY_BARRIER_FLAG in ObLogBaseHeader
    header
};
const HEADER_LEN: usize = LOG_BASE_HEADER.len() + MAGIC.len() + 1 + 8 + 8;
const REDO_DELETE_FLAG: u64 = 1 << 31;
const REDO: u8 = 0;
const REDO_WITH_DML: u8 = 6;
const COMMIT_EFFECTS: u8 = 7;
const FREEZE_BOUNDARY: u8 = 8;
const BRANCH_UNDO: u8 = 9;
const HISTORY_FLOOR: u8 = 10;
const REDO_CHUNK: u8 = 11;
const REDO_CHUNK_HEADER_LEN: usize = HEADER_LEN + 2 * size_of::<u64>() + 2 * size_of::<u32>();
pub(crate) const REDO_CHUNK_SIZE: usize = MAX_LOG_BODY_SIZE - REDO_CHUNK_HEADER_LEN;
const MAX_SINGLE_ROW_REDO_SIZE: usize = 128 * 1024 * 1024;
pub(crate) const MAX_BRANCH_UNDO_RANGES: usize =
    (MAX_LOG_BODY_SIZE - HEADER_LEN - size_of::<u32>()) / (2 * size_of::<u64>());
#[cfg(any(feature = "cxx-bridge", test))]
const REDO_HEADER_LEN: usize = HEADER_LEN + 2 * size_of::<u64>() + size_of::<u32>();

fn redo_row_end(offset: usize, row: &Mutation<'_>) -> usize {
    offset
        .saturating_add(2 * size_of::<u32>())
        .saturating_add(row.key.len())
        .saturating_add(row.data.payload().map_or(0, <[u8]>::len))
}

fn is_valid_dml(row: &Mutation<'_>) -> bool {
    match (row.dml, row.data) {
        (None, RowData::Value(_) | RowData::Delete(_))
        | (Some(Dml::Insert | Dml::Update { .. }), RowData::Value(_))
        | (Some(Dml::Delete { .. }), RowData::Delete(_)) => true,
        (Some(Dml::Update { before }), RowData::Delta(delta)) => {
            crate::column_row::valid_delta(delta) && crate::column_row::valid_update(before, delta)
        }
        (Some(Dml::UpdateColumns { before }), RowData::Value(delta)) => {
            crate::column_row::valid_update(before, delta)
        }
        _ => false,
    }
}

fn dml_tag_and_image<'a>(row: &Mutation<'a>) -> (u8, Option<&'a [u8]>) {
    match row.dml {
        None => (0, None),
        Some(Dml::Insert) => (1, None),
        Some(Dml::Update { before }) => (2, Some(before)),
        Some(Dml::UpdateColumns { before }) => (5, Some(before)),
        // A key-only SQL projection can share the lossless delete key bytes.
        Some(Dml::Delete { before }) if row.data == RowData::Delete(Some(before)) => (4, None),
        Some(Dml::Delete { before }) => (3, Some(before)),
    }
}

fn dml_encoded_len(image: Option<&[u8]>) -> usize {
    1usize.saturating_add(image.map_or(0, |image| size_of::<u32>().saturating_add(image.len())))
}

#[cfg(any(feature = "cxx-bridge", test))]
pub(crate) fn redo_prefix(rows: &[Mutation<'_>]) -> usize {
    let mut length = REDO_HEADER_LEN;
    let mut dml_length = 0usize;
    let mut has_dml = false;
    rows.iter()
        .take_while(|row| {
            length = redo_row_end(length, row);
            dml_length = dml_length.saturating_add(dml_encoded_len(dml_tag_and_image(row).1));
            has_dml |= row.dml.is_some();
            let encoded_length = if has_dml {
                length.saturating_add(dml_length)
            } else {
                length
            };
            encoded_length <= MAX_LOG_BODY_SIZE
        })
        .count()
}

pub(crate) fn is_transaction_record(payload: &[u8]) -> bool {
    payload.get(2..4) == Some(&LOG_BASE_HEADER[2..4])
}

fn service_type(payload: &[u8]) -> Option<u16> {
    let tag = payload.get(2..4)?;
    Some(u16::from_be_bytes([tag[0], tag[1]]))
}

pub(crate) fn is_primary_metadata(payload: &[u8]) -> bool {
    const TIMESTAMP: u16 = 7;
    const TRANS_ID: u16 = 8;
    payload.len() >= LOG_BASE_HEADER.len()
        && payload[..2] == LOG_BASE_HEADER[..2]
        && matches!(service_type(payload), Some(TIMESTAMP | TRANS_ID))
}

/// Operation the storage coordinator installs at a durable commit version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EffectKind {
    CreateTablets = 1,
    /// Classifies a commit for Change Stream. It has no physical installation.
    DdlSignal = 2,
    DropTablets = 3,
    /// Prevent older write schemas from modifying the specified Tablets.
    WriteSchema = 4,
    SnapshotRetention = 5,
    /// DDL merge metadata with an independent Tablet checkpoint.
    CompleteTabletDdl = 6,
    WriteReservation = 7,
    TabletBinding = 8,
    ForkTabletMetadata = 9,
    ObjectLocks = 10,
    CreateForkTablets = 11,
    TruncateIndex = 12,
    CreateNativeTablets = 13,
    StageTabletBackfill = 14,
    FinishTabletBackfill = 15,
    ReserveTabletSequence = 16,
}

impl EffectKind {
    /// Tablet metadata can require replay even before the Rust image boundary.
    pub(crate) fn has_independent_checkpoint(self) -> bool {
        matches!(self, Self::CompleteTabletDdl | Self::TabletBinding | Self::ForkTabletMetadata | Self::TruncateIndex)
    }

    pub(crate) fn accepts(self, payload: &[u8]) -> bool {
        match self {
            Self::CreateTablets | Self::CompleteTabletDdl | Self::TabletBinding
            | Self::ForkTabletMetadata | Self::CreateForkTablets | Self::TruncateIndex
            | Self::StageTabletBackfill | Self::FinishTabletBackfill => !payload.is_empty(),
            Self::ReserveTabletSequence => payload.len() == 16,
            Self::DdlSignal => decode_schema_version(payload).is_some(),
            Self::DropTablets | Self::CreateNativeTablets => valid_tablet_ids(payload),
            Self::ObjectLocks => crate::txn::ObjectLockUpdate::decode(payload).is_some_and(|update| update.is_canonical()),
            Self::SnapshotRetention => decode_snapshot_retention(payload).is_some(),
            Self::WriteReservation => decode_write_reservation(payload).is_some(),
            Self::WriteSchema => payload.split_at_checked(8).is_some_and(|(version, ids)| {
                decode_schema_version(version).is_some() && valid_tablet_ids(ids)
            }),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SnapshotRetention {
    Hold(crate::SnapshotId),
    Release(crate::SnapshotId),
}

impl SnapshotRetention {
    pub(crate) fn encode(self) -> StorageEffect<[u8; 9]> {
        let (id, tag) = match self {
            Self::Hold(id) => (id, 0),
            Self::Release(id) => (id, 1),
        };
        let mut payload = [tag; 9];
        payload[..8].copy_from_slice(&id.0.get().to_le_bytes());
        StorageEffect { kind: EffectKind::SnapshotRetention, payload }
    }
}

fn decode_snapshot_retention(payload: &[u8]) -> Option<SnapshotRetention> {
    let (tag, bytes) = payload.split_last()?;
    let id = crate::SnapshotId(NonZeroU64::new(u64::from_le_bytes(bytes.try_into().ok()?))?);
    match tag {
        0 => Some(SnapshotRetention::Hold(id)),
        1 => Some(SnapshotRetention::Release(id)),
        _ => None,
    }
}

fn decode_write_reservation(payload: &[u8]) -> Option<(crate::WriteReservationId, &[u8])> {
    let (owner, tablets) = payload.split_at_checked(8)?;
    let owner = crate::WriteReservationId(NonZeroU64::new(u64::from_le_bytes(owner.try_into().ok()?))?);
    (tablets.is_empty() || valid_tablet_ids(tablets)).then_some((owner, tablets))
}

fn valid_tablet_ids(payload: &[u8]) -> bool {
    let (ids, trailing) = payload.as_chunks::<8>();
    !ids.is_empty() && trailing.is_empty() && ids.iter().all(|id| *id != [0; 8])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageEffect<T> {
    pub kind: EffectKind,
    pub payload: T,
}

fn decode_schema_version(payload: &[u8]) -> Option<NonZeroU64> {
    NonZeroU64::new(u64::from_be_bytes(payload.try_into().ok()?))
}

impl<T: AsRef<[u8]>> StorageEffect<T> {
    pub fn schema_version(&self) -> Option<NonZeroU64> {
        if self.kind == EffectKind::DdlSignal {
            decode_schema_version(self.payload.as_ref())
        } else {
            None
        }
    }

    pub(crate) fn snapshot_retention(&self) -> Option<SnapshotRetention> {
        if self.kind == EffectKind::SnapshotRetention {
            decode_snapshot_retention(self.payload.as_ref())
        } else {
            None
        }
    }

    pub(crate) fn write_reservation(&self) -> Option<(crate::WriteReservationId, bool)> {
        (self.kind == EffectKind::WriteReservation)
            .then(|| decode_write_reservation(self.payload.as_ref()))
            .flatten()
            .map(|(owner, tablets)| (owner, !tablets.is_empty()))
    }

    pub(crate) fn object_lock_update(&self) -> Option<crate::txn::ObjectLockUpdate<'_>> {
        if self.kind == EffectKind::ObjectLocks {
            crate::txn::ObjectLockUpdate::decode(self.payload.as_ref())
        } else {
            None
        }
    }

    pub(crate) fn installs_in_engine(&self) -> bool {
        matches!(self.kind, EffectKind::SnapshotRetention | EffectKind::WriteReservation | EffectKind::ObjectLocks)
    }

    pub fn created_native_tablets(&self) -> Option<impl Iterator<Item = TabletId> + '_> {
        if self.kind != EffectKind::CreateNativeTablets {
            return None;
        }
        let ids = self.payload.as_ref();
        valid_tablet_ids(ids).then(|| {
            ids.as_chunks::<8>().0.iter().map(|&id| TabletId(u64::from_le_bytes(id)))
        })
    }

    pub fn removed_tablets(&self) -> Option<impl Iterator<Item = TabletId> + '_> {
        (self.kind == EffectKind::DropTablets)
            .then(|| self.reserved_tablets())
            .flatten()
    }

    pub(crate) fn write_schema_version(&self) -> Option<NonZeroU64> {
        (self.kind == EffectKind::WriteSchema)
            .then(|| decode_schema_version(self.payload.as_ref().get(..8)?))
            .flatten()
    }

    pub(crate) fn reserved_tablets(&self) -> Option<impl Iterator<Item = TabletId> + '_> {
        let payload = self.payload.as_ref();
        let ids = match self.kind {
            EffectKind::DropTablets => payload,
            EffectKind::WriteSchema => payload.get(8..)?,
            EffectKind::WriteReservation => decode_write_reservation(payload)?.1,
            _ => return None,
        };
        valid_tablet_ids(ids).then(|| {
            ids.as_chunks::<8>().0.iter().map(|&id| TabletId(u64::from_le_bytes(id)))
        })
    }
}

const EFFECT_HEADER_LEN: usize = 5;
const EFFECT_COUNT_LEN: usize = size_of::<u32>();

#[derive(Debug, Default)]
pub(crate) struct EffectBatch {
    effects: Vec<StorageEffect<Box<[u8]>>>,
    bytes: usize,
}

impl EffectBatch {
    pub fn push(&mut self, effect: StorageEffect<&[u8]>) -> Result<()> {
        let bytes = self
            .bytes
            .saturating_add(EFFECT_HEADER_LEN)
            .saturating_add(effect.payload.len());
        if !effect.kind.accepts(effect.payload) || bytes > MAX_LOG_BODY_SIZE - HEADER_LEN - EFFECT_COUNT_LEN {
            return Err(Error::InvalidBatch);
        }
        self.effects.push(StorageEffect {
            kind: effect.kind,
            payload: Box::from(effect.payload),
        });
        self.bytes = bytes;
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = &StorageEffect<Box<[u8]>>> {
        self.effects.iter()
    }

    pub fn len(&self) -> usize {
        self.effects.len()
    }

    pub fn truncate(&mut self, count: usize) {
        for effect in self.effects.drain(count..) {
            self.bytes -= EFFECT_HEADER_LEN + effect.payload.len();
        }
    }

    pub fn as_slice(&self) -> &[StorageEffect<Box<[u8]>>] {
        &self.effects
    }
}

#[derive(Debug)]
#[derive(Clone, Copy)]
pub(crate) struct UndoRange {
    pub after: u64,
    pub through: u64,
}

fn valid_undo_range(previous: u64, range: UndoRange) -> bool {
    previous <= range.after && range.after < range.through
}

#[derive(Clone, Copy)]
pub(crate) struct RedoChunk<'a> {
    pub tablet: TabletId,
    pub first: u64,
    pub total: usize,
    pub offset: usize,
    pub bytes: &'a [u8],
}

impl RedoChunk<'_> {
    fn is_valid(&self) -> bool {
        self.first > 0 && (MAX_LOG_BODY_SIZE + 1..=MAX_SINGLE_ROW_REDO_SIZE).contains(&self.total)
            && self.offset < self.total && self.offset % REDO_CHUNK_SIZE == 0
            && self.bytes.len() == REDO_CHUNK_SIZE.min(self.total - self.offset)
    }

    pub(crate) fn is_last(&self) -> bool {
        self.offset + self.bytes.len() == self.total
    }
}

pub(crate) struct RedoAssembly {
    tablet: TabletId,
    first: u64,
    total: usize,
    offset: usize,
}

impl RedoAssembly {
    pub(crate) fn start(chunk: RedoChunk<'_>) -> Result<Self> {
        if chunk.offset != 0 {
            return Err(Error::InvalidLog);
        }
        Ok(Self { tablet: chunk.tablet, first: chunk.first, total: chunk.total, offset: 0 })
    }

    pub(crate) fn append(&mut self, chunk: RedoChunk<'_>) -> Result<()> {
        if chunk.tablet != self.tablet || chunk.first != self.first
            || chunk.total != self.total || chunk.offset != self.offset
        {
            return Err(Error::InvalidLog);
        }
        self.offset += chunk.bytes.len();
        Ok(())
    }
}

pub(crate) enum Event<'a> {
    Redo {
        tablet: TabletId,
        first: u64,
        rows: &'a [Mutation<'a>],
    },
    RedoChunk(RedoChunk<'a>),
    Undo {
        after: u64,
        through: u64,
    },
    BranchUndo(&'a [UndoRange]),
    Decision(Decision),
    CommitEffects(&'a EffectBatch),
    ReserveIds(u64),
    FreezeBoundary,
    HistoryFloor(u64),
}

const REDO_TAG_OFFSET: usize = LOG_BASE_HEADER.len() + MAGIC.len();
const REDO_ROW_COUNT_OFFSET: usize = HEADER_LEN + 2 * size_of::<u64>();
const REDO_ROWS_OFFSET: usize = REDO_ROW_COUNT_OFFSET + size_of::<u32>();

/// A transaction's ordered redo records share one allocation. The length
/// prefixes are private to this buffer. Each WAL record retains its own
/// tablet, part and row sequences for independent replay and change delivery.
#[derive(Default)]
pub(crate) struct RedoBuffer {
    bytes: Vec<u8>,
    last: usize,
    pub records: usize,
}

impl RedoBuffer {
    pub const BYTES: usize = 16 * 1024;
    const PREFIX: usize = size_of::<u16>();

    pub fn fits_empty(record: &[u8]) -> bool {
        record.len() + Self::PREFIX <= Self::BYTES
    }

    /// Adopt the encoded first record. The owning transaction publishes it
    /// after staging the rows, or releases the entire charge on failure.
    pub fn prepare_first(record: &mut Vec<u8>, used: &AtomicUsize, limit: usize) -> Option<Self> {
        if !Self::fits_empty(record) { return None; }
        let target = (record.len() + Self::PREFIX).next_power_of_two();
        if record.try_reserve_exact(target - record.len()).is_err() {
            return None;
        }
        let charge = record.capacity();
        used.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(charge).filter(|&bytes| bytes <= limit)
        }).ok()?;
        let len = record.len();
        let mut bytes = std::mem::take(record);
        bytes.extend_from_slice(&[0; Self::PREFIX]);
        bytes.copy_within(..len, Self::PREFIX);
        bytes[..Self::PREFIX].copy_from_slice(&(len as u16).to_le_bytes());
        Some(Self { bytes, last: 0, records: 0 })
    }

    pub fn publish_first(&mut self) {
        debug_assert_eq!(self.records, 0);
        self.records = 1;
    }

    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    fn joins_last(&self, record: &[u8]) -> bool {
        let start = self.last + Self::PREFIX;
        self.records > 0 && self.bytes[start + REDO_TAG_OFFSET] == record[REDO_TAG_OFFSET]
            && self.bytes[start + HEADER_LEN..start + HEADER_LEN + 8] == record[HEADER_LEN..HEADER_LEN + 8]
    }

    fn required(&self, record: &[u8]) -> Option<usize> {
        let required = if self.joins_last(record) {
            self.bytes.len() + record.len() - REDO_ROWS_OFFSET
        } else {
            if self.records + 1 >= wal::MAX_APPEND_BATCH_REQUESTS {
                return None;
            }
            self.bytes.len() + Self::PREFIX + record.len()
        };
        (required <= Self::BYTES).then_some(required)
    }

    /// Charge only resident capacity. Grow geometrically on subsequent writes.
    /// A rejected growth leaves the buffered records and their charge intact.
    pub fn reserve(&mut self, record: &[u8], used: &AtomicUsize, limit: usize) -> bool {
        let Some(required) = self.required(record) else { return false };
        if required <= self.capacity() {
            return true;
        }
        let target = required.next_power_of_two();
        if target - self.capacity() > limit.saturating_sub(used.load(Ordering::Relaxed)) {
            return false;
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(target).is_err() {
            return false;
        }
        let increase = bytes.capacity() - self.capacity();
        if used.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(increase).filter(|&size| size <= limit)
        }).is_err() {
            return false;
        }
        bytes.extend_from_slice(&self.bytes);
        self.bytes = bytes;
        true
    }

    pub fn push(&mut self, record: &[u8]) {
        debug_assert!(self.required(record).is_some_and(|size| size <= self.capacity()));
        if self.joins_last(record) {
            let pos = self.last + Self::PREFIX + REDO_ROW_COUNT_OFFSET;
            let count = u32::from_le_bytes(self.bytes[pos..pos + 4].try_into().unwrap())
                + u32::from_le_bytes(record[REDO_ROW_COUNT_OFFSET..REDO_ROWS_OFFSET].try_into().unwrap());
            self.bytes[pos..pos + 4].copy_from_slice(&count.to_le_bytes());
            self.bytes.extend_from_slice(&record[REDO_ROWS_OFFSET..]);
        } else {
            self.last = self.bytes.len();
            self.records += 1;
            self.bytes.extend_from_slice(&[0; Self::PREFIX]);
            self.bytes.extend_from_slice(record);
        }
        let len = (self.bytes.len() - self.last - Self::PREFIX) as u16;
        self.bytes[self.last..self.last + Self::PREFIX].copy_from_slice(&len.to_le_bytes());
    }

    pub fn iter(&self) -> impl Iterator<Item = (TabletId, &[u8])> {
        let mut rest = self.bytes.as_slice();
        std::iter::from_fn(move || {
            let (prefix, body) = rest.split_first_chunk::<{ Self::PREFIX }>()?;
            let (record, tail) = body.split_at(u16::from_le_bytes(*prefix) as usize);
            rest = tail;
            let tablet = TabletId(u64::from_le_bytes(record[HEADER_LEN..HEADER_LEN + 8].try_into().unwrap()));
            Some((tablet, record))
        }).take(self.records)
    }
}

pub(crate) fn encode(id: TxId, part: u64, event: Event<'_>) -> Result<Vec<u8>> {
    let redo_limit = match event {
        Event::Redo { rows, .. } if rows.len() == 1 => MAX_SINGLE_ROW_REDO_SIZE,
        _ => MAX_LOG_BODY_SIZE,
    };
    let capacity = match event {
        Event::Redo { rows: [row], .. } => {
            let mut len = redo_row_end(REDO_ROWS_OFFSET, row);
            if row.dml.is_some() {
                len = len.saturating_add(dml_encoded_len(dml_tag_and_image(row).1));
            }
            if len > redo_limit { return Err(Error::InvalidBatch); }
            let framed_len = len + RedoBuffer::PREFIX;
            if framed_len <= RedoBuffer::BYTES { framed_len.next_power_of_two() } else { len }
        }
        _ => HEADER_LEN,
    };
    let mut data = Vec::with_capacity(capacity);
    let needs_pre_barrier = matches!(
        event,
        Event::CommitEffects(effects) if effects.effects.iter().any(|effect| effect.kind.has_independent_checkpoint())
    );
    data.extend(if needs_pre_barrier { PRE_REPLAY_BARRIER_HEADER } else { LOG_BASE_HEADER });
    data.extend(MAGIC);
    let tag = match event {
        Event::Redo { rows, .. } if rows.iter().any(|row| row.dml.is_some()) => REDO_WITH_DML,
        Event::Redo { .. } => REDO,
        Event::RedoChunk(_) => REDO_CHUNK,
        Event::Undo { .. } => 1,
        Event::BranchUndo(_) => BRANCH_UNDO,
        Event::Decision(Decision::Commit) => 3,
        Event::CommitEffects(_) => COMMIT_EFFECTS,
        Event::Decision(Decision::Abort) => 4,
        Event::ReserveIds(_) => 5,
        Event::FreezeBoundary => FREEZE_BOUNDARY,
        Event::HistoryFloor(_) => HISTORY_FLOOR,
    };
    data.push(tag);
    data.extend(id.0.to_le_bytes());
    data.extend(part.to_le_bytes());

    match event {
        Event::Redo {
            tablet,
            first,
            rows,
        } => {
            data.extend(tablet.0.to_le_bytes());
            data.extend(first.to_le_bytes());
            let count = u32::try_from(rows.len()).map_err(|_| Error::InvalidBatch)?;
            if count == 0 {
                return Err(Error::InvalidBatch);
            }
            data.extend(count.to_le_bytes());
            for row in rows {
                let key_len = u32::try_from(row.key.len()).map_err(|_| Error::InvalidBatch)?;
                let (dml_tag, image) = dml_tag_and_image(row);
                let end = redo_row_end(data.len(), row);
                let end = if tag == REDO_WITH_DML {
                    end.saturating_add(dml_encoded_len(image))
                } else {
                    end
                };
                if key_len == 0
                    || matches!(row.data, RowData::Delete(Some([])))
                    || !is_valid_dml(row)
                    || end > redo_limit
                {
                    return Err(Error::InvalidBatch);
                }
                data.extend(key_len.to_le_bytes());
                data.extend((row_data_len(row.data, REDO_DELETE_FLAG) as u32).to_le_bytes());
                data.extend(row.key);
                if let Some(payload) = row.data.payload() {
                    data.extend(payload);
                }
                if tag == REDO_WITH_DML {
                    data.push(dml_tag);
                    if let Some(image) = image {
                        data.extend((image.len() as u32).to_le_bytes());
                        data.extend(image);
                    }
                }
            }
        }
        Event::RedoChunk(chunk) => {
            if !chunk.is_valid() {
                return Err(Error::InvalidBatch);
            }
            data.extend(chunk.tablet.0.to_le_bytes());
            data.extend(chunk.first.to_le_bytes());
            data.extend((chunk.total as u32).to_le_bytes());
            data.extend((chunk.offset as u32).to_le_bytes());
            data.extend(chunk.bytes);
        }
        Event::Undo { after, through } => {
            data.extend(after.to_le_bytes());
            data.extend(through.to_le_bytes());
        }
        Event::BranchUndo(ranges) => {
            if ranges.is_empty() || ranges.len() > MAX_BRANCH_UNDO_RANGES {
                return Err(Error::InvalidBatch);
            }
            data.extend((ranges.len() as u32).to_le_bytes());
            let mut previous = 0;
            for &range in ranges {
                if !valid_undo_range(previous, range) {
                    return Err(Error::InvalidBatch);
                }
                data.extend(range.after.to_le_bytes());
                data.extend(range.through.to_le_bytes());
                previous = range.through;
            }
        }
        Event::ReserveIds(through) | Event::HistoryFloor(through) => data.extend(through.to_le_bytes()),
        Event::CommitEffects(effects) => {
            data.reserve(EFFECT_COUNT_LEN + effects.bytes);
            data.extend((effects.len() as u32).to_le_bytes());
            for effect in &effects.effects {
                data.push(effect.kind as u8);
                data.extend((effect.payload.len() as u32).to_le_bytes());
                data.extend(effect.payload.as_ref());
            }
        }
        Event::Decision(_) | Event::FreezeBoundary => {}
    }
    Ok(data)
}

pub(crate) enum Decoded<'a> {
    Redo {
        tablet: TabletId,
        first: u64,
        rows: Vec<Mutation<'a>>,
    },
    RedoChunk(RedoChunk<'a>),
    Undo {
        after: u64,
        through: u64,
    },
    BranchUndo(Vec<UndoRange>),
    Decision(Decision),
    CommitEffects(Vec<StorageEffect<&'a [u8]>>),
    ReserveIds(u64),
    FreezeBoundary,
    HistoryFloor(u64),
}

pub(crate) fn decode(data: &[u8]) -> Result<(TxId, u64, Decoded<'_>)> {
    decode_record(data, MAX_LOG_BODY_SIZE)
}

pub(crate) fn decode_joined_redo<'a>(
    data: &'a [u8], expected_id: TxId, expected_part: u64, chunk: RedoChunk<'_>,
) -> Result<Decoded<'a>> {
    let (id, part, event) = decode_record(data, MAX_SINGLE_ROW_REDO_SIZE)?;
    if id != expected_id || part != expected_part || data.len() != chunk.total
        || !matches!(&event, Decoded::Redo { tablet, first, rows }
            if *tablet == chunk.tablet && *first == chunk.first && rows.len() == 1)
    {
        return Err(Error::InvalidLog);
    }
    Ok(event)
}

fn decode_record(data: &[u8], size_limit: usize) -> Result<(TxId, u64, Decoded<'_>)> {
    if data.len() < HEADER_LEN || data.len() > size_limit {
        return Err(Error::InvalidLog);
    }
    let mut data = Decoder(data);
    let header = data.take(LOG_BASE_HEADER.len())?;
    let has_pre_barrier = header == PRE_REPLAY_BARRIER_HEADER;
    if (header != LOG_BASE_HEADER && !has_pre_barrier) || data.take(MAGIC.len())? != MAGIC {
        return Err(Error::InvalidLog);
    }
    let tag = data.take(1)?[0];
    let id = TxId(data.u64()?);
    let part = data.u64()?;
    if has_pre_barrier && tag != COMMIT_EFFECTS {
        return Err(Error::InvalidLog);
    }
    let stream_record = matches!(tag, 5 | FREEZE_BOUNDARY | HISTORY_FLOOR);
    if (stream_record && (id.0 != 0 || part != 0)) || (!stream_record && (id.0 == 0 || part == 0)) {
        return Err(Error::InvalidLog);
    }

    let event = match tag {
        REDO | REDO_WITH_DML => {
            let tablet = TabletId(data.u64()?);
            let first = data.u64()?;
            let count = data.u32()? as usize;
            if count == 0 || count > data.0.len() / 9 {
                return Err(Error::InvalidLog);
            }
            let mut rows = Vec::with_capacity(count);
            for _ in 0..count {
                let key_len = data.u32()?;
                let value_len = data.u32()?;
                if key_len == 0 {
                    return Err(Error::InvalidLog);
                }
                let key = data.take(key_len as usize)?;
                let row_data = data.row_data(u64::from(value_len), REDO_DELETE_FLAG, tag == REDO_WITH_DML)?;
                let dml = if tag == REDO_WITH_DML {
                    data.dml(row_data)?
                } else {
                    None
                };
                let row = Mutation {
                    key,
                    data: row_data,
                    dml,
                };
                if !is_valid_dml(&row) {
                    return Err(Error::InvalidLog);
                }
                rows.push(row);
            }
            Decoded::Redo {
                tablet,
                first,
                rows,
            }
        }
        REDO_CHUNK => {
            let chunk = RedoChunk {
                tablet: TabletId(data.u64()?),
                first: data.u64()?,
                total: data.u32()? as usize,
                offset: data.u32()? as usize,
                bytes: data.take(data.0.len())?,
            };
            if !chunk.is_valid() {
                return Err(Error::InvalidLog);
            }
            Decoded::RedoChunk(chunk)
        }
        1 => Decoded::Undo {
            after: data.u64()?,
            through: data.u64()?,
        },
        BRANCH_UNDO => {
            let count = data.u32()? as usize;
            if count == 0 || count > data.0.len() / (2 * size_of::<u64>()) {
                return Err(Error::InvalidLog);
            }
            let mut ranges = Vec::with_capacity(count);
            let mut previous = 0;
            for _ in 0..count {
                let range = UndoRange { after: data.u64()?, through: data.u64()? };
                if !valid_undo_range(previous, range) {
                    return Err(Error::InvalidLog);
                }
                previous = range.through;
                ranges.push(range);
            }
            Decoded::BranchUndo(ranges)
        }
        3 => Decoded::Decision(Decision::Commit),
        4 => Decoded::Decision(Decision::Abort),
        5 => Decoded::ReserveIds(data.u64()?),
        FREEZE_BOUNDARY => Decoded::FreezeBoundary,
        HISTORY_FLOOR => Decoded::HistoryFloor(data.u64()?),
        COMMIT_EFFECTS => {
            let count = data.u32()? as usize;
            if count == 0 || count > data.0.len() / (EFFECT_HEADER_LEN + 1) {
                return Err(Error::InvalidLog);
            }
            let mut effects = Vec::with_capacity(count);
            for _ in 0..count {
                let kind = match data.take(1)?[0] {
                    1 => EffectKind::CreateTablets,
                    2 => EffectKind::DdlSignal,
                    3 => EffectKind::DropTablets,
                    4 => EffectKind::WriteSchema,
                    5 => EffectKind::SnapshotRetention,
                    6 => EffectKind::CompleteTabletDdl,
                    7 => EffectKind::WriteReservation,
                    8 => EffectKind::TabletBinding,
                    9 => EffectKind::ForkTabletMetadata,
                    10 => EffectKind::ObjectLocks,
                    11 => EffectKind::CreateForkTablets,
                    12 => EffectKind::TruncateIndex,
                    13 => EffectKind::CreateNativeTablets,
                    14 => EffectKind::StageTabletBackfill,
                    15 => EffectKind::FinishTabletBackfill,
                    16 => EffectKind::ReserveTabletSequence,
                    _ => return Err(Error::InvalidLog),
                };
                let len = data.u32()? as usize;
                let payload = data.take(len)?;
                if !kind.accepts(payload) {
                    return Err(Error::InvalidLog);
                }
                effects.push(StorageEffect { kind, payload });
            }
            if has_pre_barrier != effects.iter().any(|effect| effect.kind.has_independent_checkpoint()) {
                return Err(Error::InvalidLog);
            }
            Decoded::CommitEffects(effects)
        }
        _ => return Err(Error::InvalidLog),
    };
    if !data.0.is_empty() {
        return Err(Error::InvalidLog);
    }
    Ok((id, part, event))
}

pub(crate) fn is_effect_commit(record: &[u8]) -> bool {
    record.get(LOG_BASE_HEADER.len() + MAGIC.len()) == Some(&COMMIT_EFFECTS)
}

pub(crate) fn committed_schema_version(record: &[u8]) -> Result<Option<(TxId, NonZeroU64)>> {
    if record.len() < HEADER_LEN
        || !(record.starts_with(&LOG_BASE_HEADER) || record.starts_with(&PRE_REPLAY_BARRIER_HEADER))
        || !record[LOG_BASE_HEADER.len()..].starts_with(&MAGIC)
    {
        return Err(Error::InvalidLog);
    }
    if !is_effect_commit(record) {
        return Ok(None);
    }
    let (id, _, Decoded::CommitEffects(effects)) = decode(record)? else {
        return Err(Error::InvalidLog);
    };
    Ok(max_schema_version(&effects).map(|version| (id, version)))
}

pub(crate) fn max_schema_version(effects: &[StorageEffect<&[u8]>]) -> Option<NonZeroU64> {
    effects.iter().filter_map(StorageEffect::schema_version).max()
}

// The high bit marks a tombstone and the next bit marks a delta. The
// all-ones length remains the plain tombstone.
pub(crate) fn row_data_len(data: RowData<&[u8]>, delete_flag: u64) -> u64 {
    match data {
        RowData::Value(value) => value.len() as u64,
        RowData::Delta(delta) => (delete_flag >> 1) | delta.len() as u64,
        RowData::Delete(None) => delete_flag | (delete_flag - 1),
        RowData::Delete(Some(row_key)) => delete_flag | row_key.len() as u64,
    }
}

pub(crate) struct Decoder<'a>(pub &'a [u8]);

impl<'a> Decoder<'a> {
    pub(crate) fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (first, rest) = self.0.split_at_checked(count).ok_or(Error::InvalidLog)?;
        self.0 = rest;
        Ok(first)
    }

    pub(crate) fn row_data(
        &mut self,
        encoded_len: u64,
        delete_flag: u64,
        allow_delta: bool,
    ) -> Result<RowData<&'a [u8]>> {
        if encoded_len == (delete_flag | (delete_flag - 1)) {
            return Ok(RowData::Delete(None));
        }
        let is_delete = encoded_len & delete_flag != 0;
        let delta_flag = if allow_delta { delete_flag >> 1 } else { 0 };
        let is_delta = encoded_len & delta_flag != 0;
        let length = encoded_len & !(delete_flag | delta_flag);
        if length > self.0.len() as u64 || ((is_delete || is_delta) && length == 0)
            || (is_delete && is_delta)
        {
            return Err(Error::InvalidLog);
        }
        let payload = self.take(length as usize)?;
        if is_delete {
            Ok(RowData::Delete(Some(payload)))
        } else if is_delta {
            Ok(RowData::Delta(payload))
        } else {
            Ok(RowData::Value(payload))
        }
    }

    fn dml(&mut self, row_data: RowData<&'a [u8]>) -> Result<Option<Dml<&'a [u8]>>> {
        let tag = self.take(1)?[0];
        let dml = match tag {
            0 => return Ok(None),
            1 => Dml::Insert,
            2 | 3 | 5 => {
                let length = self.u32()? as usize;
                let before = self.take(length)?;
                match tag {
                    2 => Dml::Update { before },
                    3 => Dml::Delete { before },
                    _ => Dml::UpdateColumns { before },
                }
            }
            4 => {
                let RowData::Delete(Some(before)) = row_data else {
                    return Err(Error::InvalidLog);
                };
                Dml::Delete { before }
            }
            _ => return Err(Error::InvalidLog),
        };
        Ok(Some(dml))
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}
