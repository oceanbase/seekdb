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

use std::io::{Read, Write};
use std::ops::Bound;
use std::sync::Arc;

use transaction::{FrozenRowVersion, TxId, FrozenTabletData, TabletPublication};

use super::{PinnedTable, Backfill, BackfillAttempt, Error, MajorColumnSum, PhysicalRow, PhysicalTablet, TabletRestorePoint, TabletStore};

const MAGIC: [u8; 8] = *b"OBTAB006";
const PHYSICAL_MAGIC: [u8; 8] = *b"OBTAB008";
const TABLE_END: u8 = 3;
const END: u8 = 2;

impl PhysicalTablet {
    fn image_coverage(
        &self,
        replay_scn: u64,
        replay_lsn: u64,
    ) -> Result<Option<TabletPublication>, Error> {
        let point = self.restore_point();
        let coverage = match point.coverage {
            Some(root) if root.through > replay_scn && replay_scn != 0 && replay_lsn != 0 => {
                Some(TabletPublication { through: replay_scn, replay_lsn, ..root })
            }
            Some(root) if root.through > replay_scn => None,
            root => root,
        };
        let (through, lsn) = coverage.map_or((0, 0), |root| (root.through, root.replay_lsn));
        if point.history_floor > through || lsn > replay_lsn {
            return Err(Error::InvalidExport);
        }
        Ok(coverage)
    }

    /// Write the versions through the transaction checkpoint used by the receiver.
    pub fn write_image(
        &self,
        mut writer: impl Write,
        replay_scn: u64,
        replay_lsn: u64,
    ) -> Result<(), Error> {
        let point = self.restore_point();
        let coverage = self.image_coverage(replay_scn, replay_lsn)?;
        let (through, lsn) = coverage.map_or((0, 0), |root| (root.through, root.replay_lsn));

        // Flattening resolved rows would lose their sequence and truncate
        // commits beyond the source flush root.
        let physical = self.tables.iter().any(|table| table.needs_sequence_merge());
        if physical && (coverage != point.coverage || point.attempt.is_some()) {
            return Err(Error::InvalidExport);
        }
        writer.write_all(if physical { &PHYSICAL_MAGIC } else { &MAGIC })?;
        let sequence = super::sequence::Counter::read(&self.snapshot, self.tablet)?;
        let major_baseline = self.major_baseline()?.filter(|&version| version <= through).unwrap_or(0);
        for field in [point.tablet.0, through, lsn, point.history_floor] {
            writer.write_all(&field.to_be_bytes())?;
        }
        // Zero is not a valid row ID bound and introduces a sequence position.
        match sequence {
            super::sequence::Counter::RowIds(bound) => writer.write_all(&bound.to_be_bytes())?,
            super::sequence::Counter::Position(position) => {
                writer.write_all(&0u64.to_be_bytes())?;
                writer.write_all(&super::sequence::encode_position(position))?;
            }
        }
        writer.write_all(&major_baseline.to_be_bytes())?;
        writer.write_all(&point.backfill.map_or([0; 16], Backfill::encode))?;
        writer.write_all(&point.attempt.map_or([0; 32], BackfillAttempt::encode))?;
        for sum in self.major_sums(through)? {
            let sum = sum?;
            writer.write_all(&sum.encode())?;
            if sum.version <= point.history_floor {
                break;
            }
        }
        writer.write_all(&0_u64.to_be_bytes())?;
        let row_limit = point.attempt.map_or(through, |attempt| attempt.base_version.get());
        if physical {
            for table in &self.tables {
                for row in table.version_rows(crate::kv::Range::all(), false) {
                    let row = row.map_err(Error::sstable)?;
                    let (tag, payload) = match row.data {
                        FrozenTabletData::Value(value) => (0, value),
                        FrozenTabletData::Delete(key) => (1, key),
                        _ => return Err(Error::Corrupt),
                    };
                    match row.version {
                        FrozenRowVersion::Pending { transaction, sequence } => {
                            writer.write_all(&[4 + tag])?;
                            writer.write_all(&transaction.0.to_be_bytes())?;
                            writer.write_all(&sequence.to_be_bytes())?;
                        }
                        FrozenRowVersion::Resolved { version, sequence } => {
                            if version > replay_scn { return Err(Error::InvalidExport); }
                            writer.write_all(&[6 + tag])?;
                            writer.write_all(&version.to_be_bytes())?;
                            writer.write_all(&sequence.to_be_bytes())?;
                        }
                        FrozenRowVersion::Committed { version } => {
                            writer.write_all(&[tag])?;
                            writer.write_all(&version.to_be_bytes())?;
                        }
                    }
                    write_payload(&mut writer, &row.key, &payload)?;
                }
                writer.write_all(&[TABLE_END])?;
            }
        } else {
            for row in self.versions_at(Bound::Unbounded, Bound::Unbounded, row_limit)? {
                let row = row?;
                let (kind, payload) = match row.data {
                    FrozenTabletData::Value(value) => (0, value),
                    FrozenTabletData::Delete(key) => (1, key),
                    _ => return Err(Error::Corrupt),
                };
                writer.write_all(&[kind])?;
                writer.write_all(&row.version.to_be_bytes())?;
                write_payload(&mut writer, &row.key, &payload)?;
            }
        }
        writer.write_all(&[END])?;
        writer.flush()?;
        Ok(())
    }
}

impl TabletStore {
    pub fn read_image(
        &self, source: &PhysicalTablet, replay_scn: u64, mut reader: impl Read,
    ) -> Result<(), Error> {
        let tablet = source.id();
        let magic = read_bytes::<8>(&mut reader)?;
        if (magic != MAGIC && magic != PHYSICAL_MAGIC) || read_u64(&mut reader)? != tablet.0 {
            return Err(Error::InvalidExport);
        }
        let through = read_u64(&mut reader)?;
        let replay_lsn = read_u64(&mut reader)?;
        let history_floor = read_u64(&mut reader)?;
        let sequence = match read_u64(&mut reader)? {
            0 => {
                let mut bytes = [0; super::sequence::POSITION_LEN];
                reader.read_exact(&mut bytes)?;
                super::sequence::Counter::Position(super::sequence::decode_position(&bytes)?)
            }
            bound => super::sequence::Counter::RowIds(bound),
        };
        let major_baseline = std::num::NonZeroU64::new(read_u64(&mut reader)?).map(std::num::NonZeroU64::get);
        let coverage = match (through, replay_lsn) {
            (0, 0) => None,
            (0, _) | (_, 0) => return Err(Error::InvalidExport),
            _ => Some(TabletPublication { tablet, from_exclusive: 0, through, replay_lsn }),
        };
        let bytes = read_bytes::<16>(&mut reader)?;
        let backfill = Backfill::decode(&bytes)?;
        let bytes = read_bytes::<32>(&mut reader)?;
        let attempt = if bytes == [0; 32] {
            None
        } else {
            Some(BackfillAttempt::decode(&bytes)?.0)
        };
        let mut major_sums = Vec::new();
        loop {
            let version = read_bytes::<8>(&mut reader)?;
            if version == [0; 8] {
                break;
            }
            let mut bytes = [0; MajorColumnSum::SIZE];
            bytes[..8].copy_from_slice(&version);
            reader.read_exact(&mut bytes[8..])?;
            let sum = MajorColumnSum::decode(&bytes)?;
            if sum.version > through || major_sums.last().is_some_and(|previous: &MajorColumnSum| {
                previous.version <= history_floor || previous.version <= sum.version
            }) {
                return Err(Error::InvalidExport);
            }
            major_sums.push(sum);
        }
        let point = TabletRestorePoint { tablet, coverage, history_floor, backfill, attempt };
        if magic == PHYSICAL_MAGIC {
            if through == 0 || through > replay_scn || attempt.is_some() { return Err(Error::InvalidExport); }
            return self.restore_tablet_tables(point, sequence, major_baseline, &major_sums, || {
                let mut tables = Vec::new();
                let mut writer = None;
                loop {
                    let [tag] = read_bytes(&mut reader)?;
                    match tag {
                        END if writer.is_none() && reader.read(&mut [0])? == 0 => break,
                        TABLE_END => {
                            let builder: storage::sstable::RowWriter<'_> = writer.take().ok_or(Error::InvalidExport)?;
                            let table = PinnedTable::new(builder.finish().map_err(Error::sstable)?.ok_or(Error::InvalidExport)?);
                            table.bind_decisions(|id, _| source.tables.iter().find_map(|t| t.decision(id))
                                .ok_or(transaction::Error::ReplayIncomplete)).map_err(Error::transaction)?;
                            tables.push(table);
                        }
                        0 | 1 | 4..=7 => {
                            let first = read_u64(&mut reader)?;
                            let version = if tag < 2 && first > 0 && first <= through {
                                FrozenRowVersion::Committed { version: first }
                            } else if tag >= 6 && first > 0 && first <= replay_scn {
                                FrozenRowVersion::Resolved { version: first, sequence: read_u64(&mut reader)? }
                            } else if (4..=5).contains(&tag) && first > 0 {
                                FrozenRowVersion::Pending { transaction: TxId(first), sequence: read_u64(&mut reader)? }
                            } else { return Err(Error::InvalidExport); };
                            let (key, data) = read_payload(&mut reader, tag & 1)?;
                            if writer.is_none() { writer = Some(self.row_writer(tablet)?); }
                            writer.as_mut().unwrap().append_version(&key, version, &data).map_err(Error::sstable)?;
                        }
                        _ => return Err(Error::InvalidExport),
                    }
                }
                Ok(tables)
            });
        }
        let rows = std::iter::from_fn(|| read_row(&mut reader).transpose());
        self.restore_tablet_image(point, sequence, major_baseline, &major_sums, rows)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Transfer(error)
    }
}

fn read_row(reader: &mut impl Read) -> Result<Option<PhysicalRow>, Error> {
    let [kind] = read_bytes::<1>(reader)?;
    if kind == END {
        if reader.read(&mut [0])? != 0 {
            return Err(Error::InvalidExport);
        }
        return Ok(None);
    }
    if kind > 1 {
        return Err(Error::InvalidExport);
    }
    let version = read_u64(reader)?;
    let (key, data) = read_payload(reader, kind)?;
    Ok(Some(PhysicalRow { key, version, data }))
}

fn write_payload(writer: &mut impl Write, key: &[u8], payload: &[u8]) -> Result<(), Error> {
    writer.write_all(&(key.len() as u32).to_be_bytes())?;
    writer.write_all(&(payload.len() as u32).to_be_bytes())?;
    writer.write_all(key)?;
    writer.write_all(payload)?;
    Ok(())
}

fn read_payload(reader: &mut impl Read, kind: u8) -> Result<(Vec<u8>, FrozenTabletData), Error> {
    let key_len = u32::from_be_bytes(read_bytes(reader)?) as usize;
    let value_len = u32::from_be_bytes(read_bytes(reader)?) as usize;
    if key_len > storage::sstable::MAX_SPANNING_KEY_BYTES || value_len > storage::sstable::MAX_STORED_VALUE_BYTES {
        return Err(Error::InvalidExport);
    }
    let mut key = vec![0; key_len];
    let mut value = vec![0; value_len];
    reader.read_exact(&mut key)?;
    reader.read_exact(&mut value)?;
    let data = if kind == 0 {
        FrozenTabletData::Value(Arc::from(value))
    } else {
        FrozenTabletData::Delete(Arc::from(value))
    };
    Ok((key, data))
}

fn read_u64(reader: &mut impl Read) -> Result<u64, Error> {
    Ok(u64::from_be_bytes(read_bytes(reader)?))
}

fn read_bytes<const N: usize>(reader: &mut impl Read) -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}
