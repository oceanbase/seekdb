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

//! Portable checkpoint records. Only transaction facts travel between stores.
//! Allocation maps, dependency edges and SSTable references are rebuilt locally.
use super::{Error, Key, PhysicalTablet, TabletId, TabletStore};
use crate::transfer::{number, read_number};
use std::io::{Read, Write};
use transaction::CheckpointRecords;

const CHUNK: usize = 128 * 1024;

fn blob(out: &mut impl Write, bytes: &[u8]) -> Result<(), Error> {
    number(out, bytes.len() as u64)?;
    out.write_all(bytes)?;
    Ok(())
}

fn read_blob(input: &mut impl Read, limit: usize) -> Result<Vec<u8>, Error> {
    let size = read_number(input)?;
    if size > limit as u64 {
        return Err(Error::InvalidExport);
    }
    let mut value = vec![0; size as usize];
    input.read_exact(&mut value)?;
    Ok(value)
}

pub(crate) fn write_roots(
    roots: &[PhysicalTablet],
    scn: u64,
    end: u64,
    mut out: impl Write,
) -> Result<(), Error> {
    let snap = &roots.first().ok_or(Error::InvalidExport)?.snapshot;
    if let Some(dir) = TabletStore::directory(snap)? {
        blob(&mut out, &dir.head)?;
        number(&mut out, dir.entries.len() as u64)?;
        for (name, value) in dir.entries {
            blob(&mut out, &name)?;
            blob(&mut out, &value)?;
            if CheckpointRecords::is_page(&name) {
                let key = [&[Key::CheckpointPage as u8][..], &name].concat();
                blob(&mut out, &snap.get(&key)?.ok_or(Error::Corrupt)?)?;
            }
        }
    } else {
        number(&mut out, 0)?;
    }
    for pair in snap.scan(Key::Decision.range())? {
        let (key, chunk) = pair?;
        if key.len() != 17 {
            return Err(Error::Corrupt);
        }
        out.write_all(&key[1..])?;
        blob(&mut out, &chunk)?;
    }
    number(&mut out, 0)?;
    for key in snap.scan_keys(Key::Retired.range())? {
        number(
            &mut out,
            Key::Retired.tablet(&key?).ok_or(Error::Corrupt)?.0,
        )?;
    }
    number(&mut out, 0)?;
    number(&mut out, roots.len() as u64)?;
    for root in roots {
        number(&mut out, root.id().0)?;
        root.write_image(&mut out, scn, end)?;
    }
    Ok(())
}

impl TabletStore {
    pub(crate) fn install_roots(&self, scn: u64, mut input: impl Read) -> Result<(), Error> {
        let head = read_blob(&mut input, CHUNK)?;
        if !head.is_empty() {
            let mut txn = self.store.begin()?;
            txn.put(&[Key::Recovery as u8], &head)?;
            txn.commit()?;
            let mut last = Vec::new();
            for _ in 0..read_number(&mut input)? {
                let name = read_blob(&mut input, 256)?;
                if name <= last {
                    return Err(Error::InvalidExport);
                }
                let value = read_blob(&mut input, 64 << 20)?;
                let mut txn = self.store.begin()?;
                for index in 0..value.len().div_ceil(CHUNK).max(1) {
                    let key = [
                        &[Key::Recovery as u8][..],
                        &name,
                        &(index as u64).to_be_bytes(),
                    ]
                    .concat();
                    txn.put(
                        &key,
                        &value[index * CHUNK..value.len().min((index + 1) * CHUNK)],
                    )?;
                }
                if CheckpointRecords::is_page(&name) {
                    let key = [&[Key::CheckpointPage as u8][..], &name].concat();
                    txn.put(&key, &read_blob(&mut input, 64 << 20)?)?;
                }
                txn.commit()?;
                last = name;
            }
        }
        loop {
            let id = read_number(&mut input)?;
            if id == 0 {
                break;
            }
            let index = read_number(&mut input)?;
            let key = [
                &[Key::Decision as u8][..],
                &id.to_be_bytes(),
                &index.to_be_bytes(),
            ]
            .concat();
            let mut txn = self.store.begin()?;
            txn.put(&key, &read_blob(&mut input, CHUNK)?)?;
            txn.commit()?;
        }
        loop {
            let id = read_number(&mut input)?;
            if id == 0 {
                break;
            }
            let mut txn = self.store.begin()?;
            txn.put(&Key::Retired.for_tablet(TabletId(id)), &[])?;
            txn.commit()?;
        }
        for _ in 0..read_number(&mut input)? {
            let id = TabletId(read_number(&mut input)?);
            self.read_image(id, scn, &mut input)?;
        }
        self.check_root(crate::METADATA_TABLET)
    }
}
