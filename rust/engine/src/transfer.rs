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

//! Physical image and group streams. Publication and destination policy live
//! outside storage. The caller must discard a failed staging directory.
use super::{Error, StorageDirectory, StorageEngine, TabletStore};
use std::io::{self, Read, Write};
use wal::{BaseInfo, Env, ImportedGroup, Stream};

const IMAGE: &[u8; 8] = b"ROWIMG01";
const LOG: &[u8; 8] = b"ROWLOG01";

pub(super) fn number(out: &mut impl Write, value: u64) -> io::Result<()> {
    out.write_all(&value.to_be_bytes())
}
pub(super) fn read_number(input: &mut impl Read) -> io::Result<u64> {
    let mut value = [0; 8];
    input.read_exact(&mut value)?;
    Ok(u64::from_be_bytes(value))
}
fn invalid() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or discontinuous physical stream",
    )
    .into()
}
fn token(base: BaseInfo) -> [u64; 5] {
    [
        base.curr_lsn,
        base.prev_lsn,
        base.prev_scn,
        base.prev_log_id as u64,
        base.prev_accumulated_checksum,
    ]
}
fn position(input: &mut impl Read) -> io::Result<BaseInfo> {
    Ok(BaseInfo {
        curr_lsn: read_number(input)?,
        prev_lsn: read_number(input)?,
        prev_scn: read_number(input)?,
        prev_log_id: read_number(input)? as i64,
        prev_accumulated_checksum: read_number(input)?,
    })
}
fn tail(stream: &Stream) -> Result<BaseInfo, Error> {
    let bounds = stream.recovery_bounds().map_err(Error::wal)?;
    if !bounds.integrity {
        return Err(invalid());
    }
    stream.base_info(bounds.durable_end_lsn).map_err(Error::wal)
}
fn header(
    input: &mut impl Read,
    kind: &[u8; 8],
) -> Result<(wal::SegmentSize, BaseInfo, BaseInfo), Error> {
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != kind {
        return Err(invalid());
    }
    let geometry = read_number(input)?;
    let size = [wal::SegmentSize::Standard, wal::SegmentSize::Small]
        .into_iter()
        .find(|s| s.physical_bytes() == geometry)
        .ok_or_else(invalid)?;
    let start = position(input)?;
    let end = position(input)?;
    if start.curr_lsn > end.curr_lsn || start.prev_scn > end.prev_scn {
        return Err(invalid());
    }
    Ok((size, start, end))
}

impl StorageEngine {
    /// Export relative to the durable tail captured after pinning roots.
    /// No publication lock is held while invoking the sink.
    pub fn export_image(&self, out: impl Write) -> Result<[u64; 5], Error> {
        self.transfer(None, out)
    }
    /// The resume token includes the checksum and identity of the predecessor.
    pub fn export_wal(&self, from: [u64; 5], out: impl Write) -> Result<[u64; 5], Error> {
        self.transfer(Some(from), out)
    }
    pub fn durable_position(&self) -> Result<[u64; 5], Error> {
        tail(&self.stream).map(token)
    }
    fn transfer(&self, from: Option<[u64; 5]>, mut out: impl Write) -> Result<[u64; 5], Error> {
        let _lease = self.stream.retain_from_base().map_err(Error::wal)?;
        let bounds = self.stream.recovery_bounds().map_err(Error::wal)?;
        let start = self
            .stream
            .base_info(from.map_or(bounds.retained_lsn, |x| x[0]))
            .map_err(Error::wal)?;
        if from.is_some_and(|p| p != token(start)) {
            return Err(invalid());
        }
        let (roots, end) = if from.is_none() {
            let _selection = self.checkpoint.pin_selection()?;
            let roots = self.tablets.pin_all().map_err(Error::Tablet)?;
            (Some(roots), tail(&self.stream)?)
        } else {
            (None, tail(&self.stream)?)
        };
        out.write_all(if roots.is_some() { IMAGE } else { LOG })?;
        number(&mut out, self.stream.segment_size().physical_bytes())?;
        for field in token(start).into_iter().chain(token(end)) {
            number(&mut out, field)?
        }
        if let Some(roots) = roots {
            crate::tablet::transfer::write_roots(&roots, end.prev_scn, end.curr_lsn, &mut out)
                .map_err(Error::Tablet)?;
        }
        let mut cursor = self.stream.groups(start.curr_lsn);
        let mut next = start.curr_lsn;
        while next < end.curr_lsn {
            let record = cursor.read().map_err(Error::wal)?.ok_or_else(invalid)?;
            if record.end_lsn > end.curr_lsn || record.end_lsn <= next {
                return Err(invalid());
            }
            let g = record.group;
            for field in [
                g.source_lsn,
                g.source_scn,
                g.zero_padding_before as u64,
                g.bytes.len() as u64,
            ] {
                number(&mut out, field)?;
            }
            out.write_all(g.bytes)?;
            next = record.end_lsn;
        }
        out.flush()?;
        Ok(token(end))
    }
}

impl StorageDirectory {
    pub fn install_image(
        &self,
        metadata: crate::kv::Store,
        mut input: impl Read,
    ) -> Result<[u64; 5], Error> {
        if !self.can_create_metadata() {
            return Err(invalid());
        }
        let (size, start, end) = header(&mut input, IMAGE)?;
        let path = self.path.join("wal");
        std::fs::create_dir(&path)?;
        let env = Env::new(path, 0);
        env.start().map_err(Error::wal)?;
        let stream = env
            .create_with_segment_size(start, start.prev_scn, size)
            .map_err(Error::wal)?;
        stream.set_local_append_enabled(false).map_err(Error::wal)?;
        let tablets = TabletStore::open_with_layout(
            &self.path,
            metadata,
            crate::TableLayout::default().with_root(crate::METADATA_TABLET, None),
            file_io::DirectoryDurability::Required,
            &mut Default::default(),
        )
        .map_err(Error::Tablet)?;
        if !tablets.is_empty().map_err(Error::Tablet)? {
            return Err(invalid());
        }
        tablets
            .install_roots(end.prev_scn, &mut input)
            .map_err(Error::Tablet)?;
        import(&stream, &mut input, start, end, None)
    }
    fn local_log(&self) -> Result<(Env, Stream), Error> {
        let env = Env::new(self.path.join("wal"), 0);
        env.start().map_err(Error::wal)?;
        let stream = env.open().map_err(Error::wal)?;
        stream.set_local_append_enabled(false).map_err(Error::wal)?;
        Ok((env, stream))
    }
    /// The caller holds exclusive ownership, with SQL admission closed.
    pub fn resume_position(&self) -> Result<[u64; 5], Error> {
        let (_env, stream) = self.local_log()?;
        tail(&stream).map(token)
    }
    pub fn install_wal(
        &self,
        mut input: impl Read,
        through: Option<u64>,
    ) -> Result<[u64; 5], Error> {
        let (size, start, end) = header(&mut input, LOG)?;
        let (_env, stream) = self.local_log()?;
        if stream.segment_size() != size {
            return Err(invalid());
        }
        import(&stream, &mut input, start, end, through)
    }
}

fn import(
    stream: &Stream,
    input: &mut impl Read,
    start: BaseInfo,
    end: BaseInfo,
    through: Option<u64>,
) -> Result<[u64; 5], Error> {
    let prior = tail(stream)?;
    if prior != start || through.is_some_and(|scn| scn < prior.prev_scn || scn > end.prev_scn) {
        return Err(invalid());
    }
    let mut next = prior.curr_lsn;
    let mut bytes = Vec::new();
    let mut frames = Vec::new();
    while next < end.curr_lsn {
        let mut bounded = false;
        bytes.clear();
        frames.clear();
        // One durable publication per bounded batch. A stalled peer cannot
        // hold a WAL lock. A disconnect discards only the unsubmitted bytes.
        while next < end.curr_lsn
            && frames.len() < wal::MAX_APPEND_BATCH_REQUESTS
            && bytes.len() < wal::MAX_APPEND_BATCH_BYTES
        {
            let lsn = read_number(input)?;
            let scn = read_number(input)?;
            let zeros = u32::try_from(read_number(input)?).map_err(|_| invalid())?;
            let size = read_number(input)?;
            if next.checked_add(zeros.into()) != Some(lsn)
                || size == 0
                || size > 8 << 20
                || lsn.checked_add(size).is_none_or(|pos| pos > end.curr_lsn)
            {
                return Err(invalid());
            }
            if through.is_some_and(|limit| scn > limit) {
                bounded = true;
                break;
            }
            let offset = bytes.len();
            bytes.resize(offset + size as usize, 0);
            input.read_exact(&mut bytes[offset..])?;
            frames.push((lsn, scn, zeros, offset..bytes.len()));
            next = lsn + size;
        }
        if !frames.is_empty() {
            let groups: Vec<_> = frames
                .drain(..)
                .map(
                    |(source_lsn, source_scn, zero_padding_before, range)| ImportedGroup {
                        source_lsn,
                        source_scn,
                        zero_padding_before,
                        bytes: &bytes[range],
                    },
                )
                .collect();
            if stream.append_imported(&groups).map_err(Error::wal)?.end_lsn != next {
                return Err(invalid());
            }
        }
        if bounded {
            return tail(stream).map(token);
        }
    }
    if tail(stream)? != end || input.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    Ok(token(end))
}

impl StorageEngine {
    pub fn recovery_progress(&self) -> Result<(u64, u64), Error> {
        let driver = self.follower.as_ref().ok_or_else(invalid)?;
        let recovery = driver.lock().map_err(|_| invalid())?;
        Ok(recovery.applied_position())
    }

    /// Import is serialized with replay and passive checkpoint capture.
    pub fn follow_wal(&self, mut input: impl Read) -> Result<[u64; 5], Error> {
        let driver = self.follower.as_ref().ok_or_else(invalid)?;
        let mut recovery = driver.lock().map_err(|_| invalid())?;
        let (size, start, end) = header(&mut input, LOG)?;
        if self.stream.segment_size() != size {
            return Err(invalid());
        }
        let result = import(&self.stream, &mut input, start, end, None);
        // A disconnect may have left complete groups on disk. Apply those
        // before issuing the next durable resume token.
        super::startup::apply_log(&self.tablets, &mut recovery)?;
        result
    }
}
