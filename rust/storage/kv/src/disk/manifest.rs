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

//! Select the complete immutable file set and a matching transaction checkpoint.

use super::{DATASET, FANOUT};
use crate::{Error, Result};
use file_io::{DirectoryDurability, DirectorySyncSummary};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};
use storage_io::BlockObjectRef;
use transaction::TabletPublication;

const FORMAT: &[u8; 8] = b"KVMAN001";
const MAX_TIER: u8 = 21; // 8^21 flushes already span 2^63 WAL positions.
const MAX_RUNS: usize = (MAX_TIER as usize + 1) * (FANOUT - 1);
const MAX_MANIFEST_BYTES: usize = 48 + MAX_RUNS * 25;

pub(super) struct Manifest {
    pub(super) coverage: Option<TabletPublication>,
    pub(super) tables: Vec<(u8, BlockObjectRef)>,
    pub(super) checkpoint: Option<(usize, u64)>,
}

impl Manifest {
    pub(super) fn read(path: &Path, create: bool) -> Result<Option<Self>> {
        match File::open(path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take((MAX_MANIFEST_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                Ok(Some(Manifest::decode(&bytes)?))
            }
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut bytes = FORMAT.to_vec();
        let (slot, checksum) = self
            .checkpoint
            .map_or((0, 0), |(i, hash)| (i as u64 + 1, hash));
        for n in [
            self.coverage.map_or(0, |p| p.through),
            self.coverage.map_or(0, |p| p.replay_lsn),
            slot,
            checksum,
        ] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        for &(tier, reference) in &self.tables {
            bytes.push(tier);
            bytes.extend_from_slice(&reference.encode());
        }
        bytes.extend_from_slice(&checksum::crc32c(0, &bytes).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 48
            || bytes.len() > MAX_MANIFEST_BYTES
            || !(bytes.len() - 48).is_multiple_of(25)
            || &bytes[..8] != FORMAT
        {
            return Err(Error::Corrupt("invalid KV manifest"));
        }
        let number = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let end = bytes.len() - 8;
        if checksum::crc32c(0, &bytes[..end]) != number(end) {
            return Err(Error::Corrupt("KV manifest checksum"));
        }
        let coverage = match (number(8), number(16)) {
            (0, 0) if end == 40 => None,
            (0, _) | (_, 0) => return Err(Error::Corrupt("invalid KV coverage")),
            (through, replay_lsn) => Some(TabletPublication {
                tablet: DATASET,
                from_exclusive: 0,
                through,
                replay_lsn,
            }),
        };
        let checkpoint = match (number(24), number(32)) {
            (0, 0) => None,
            (slot @ 1..=2, hash) => Some((slot as usize - 1, hash)),
            _ => return Err(Error::Corrupt("invalid KV checkpoint slot")),
        };
        let mut tables = Vec::new();
        let mut prior = MAX_TIER;
        let mut count = 0;
        for item in bytes[40..end].chunks_exact(25) {
            let tier = item[0];
            count = if tier == prior { count + 1 } else { 1 };
            if tier > prior || count >= FANOUT {
                return Err(Error::Corrupt("invalid KV run tier"));
            }
            prior = tier;
            tables.push((tier, BlockObjectRef::decode(&item[1..])?));
        }
        Ok(Self {
            coverage,
            checkpoint,
            tables,
        })
    }
}

pub(super) fn sync_dir(
    dir: &Path,
    durability: DirectoryDurability,
    summary: &mut DirectorySyncSummary,
) -> Result<()> {
    durability
        .sync_directory(dir, summary)
        .map_err(|source| Error::DirectorySync {
            path: dir.to_owned(),
            source,
        })
}

pub(super) fn write_file(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    durability: DirectoryDurability,
    summary: &mut DirectorySyncSummary,
) -> Result<()> {
    let temporary = dir.join("metadata.tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(bytes)?;
    file_io::order_file_writes(&file)?;
    file_io::replace_file(&temporary, &dir.join(name))?;
    sync_dir(dir, durability, summary)?;
    file_io::order_device_writes(&file)?;
    Ok(())
}
