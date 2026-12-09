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

//! Publication of the transaction checkpoint in the local metadata store.
use std::ops::Bound;

use crate::records::{self, Cell, Error, Result, Schema};

const HEAD: i64 = -1;
const SLOT: i64 = 1 << 48;
const CHUNK: usize = 1024 * 1024;
const BATCH: usize = 8;

struct Head {
    first: i64,
    lsn: i64,
    size: usize,
}

pub(crate) enum Publication {
    Current,
    Superseded,
    Published { cleanup: Result<()> },
}

fn key(schema: &Schema, chunk: i64) -> Result<Vec<u8>> {
    schema.row_key(&[
        Cell::Integer(chunk),
        Cell::Integer(0),
        Cell::Blob(Vec::new()),
    ])
}

fn corrupt() -> Error {
    Error::Storage(kv::Error::Corrupt("invalid transaction checkpoint"))
}

fn record(schema: &Schema, bytes: &[u8], expected: i64) -> Result<(i64, Vec<u8>)> {
    let row = records::decode(schema, bytes)?;
    let [Cell::Integer(chunk), Cell::Integer(lsn), Cell::Blob(payload)] =
        <[Cell; 3]>::try_from(row).map_err(|_| corrupt())?
    else {
        return Err(corrupt());
    };
    if chunk != expected || lsn < 0 {
        return Err(corrupt());
    }
    Ok((lsn, payload))
}

fn head(snapshot: &kv::Snapshot, schema: &Schema) -> Result<Option<Head>> {
    let Some(bytes) = snapshot.get(&key(schema, HEAD)?)? else {
        return Ok(None);
    };
    let (lsn, payload) = record(schema, &bytes, HEAD)?;
    let payload: [u8; 16] = payload.try_into().map_err(|_| corrupt())?;
    let first = i64::from_be_bytes(payload[..8].try_into().unwrap());
    let size = i64::from_be_bytes(payload[8..].try_into().unwrap());
    let size = usize::try_from(size).map_err(|_| corrupt())?;
    if !matches!(first, 0 | SLOT) || size == 0 || size.div_ceil(CHUNK) as u64 > SLOT as u64 {
        return Err(corrupt());
    }
    Ok(Some(Head { first, lsn, size }))
}

fn visit(
    snapshot: &kv::Snapshot,
    schema: &Schema,
    selected: &Head,
    mut chunk: impl FnMut(&[u8]),
) -> Result<()> {
    let end = selected.first + selected.size.div_ceil(CHUNK) as i64;
    let mut rows = snapshot.scan(kv::Range {
        start: Bound::Included(key(schema, selected.first)?),
        end: Bound::Excluded(key(schema, end)?),
    })?;
    let mut remaining = selected.size;
    for next in selected.first..end {
        let (actual, raw) = rows.next().transpose()?.ok_or_else(corrupt)?;
        if actual != key(schema, next)? {
            return Err(corrupt());
        }
        let (lsn, payload) = record(schema, &raw, next)?;
        if lsn != selected.lsn || payload.len() != remaining.min(CHUNK) {
            return Err(corrupt());
        }
        chunk(&payload);
        remaining -= payload.len();
    }
    Ok(())
}

pub(crate) fn read(store: &kv::Store, schema: &Schema, chunk: impl FnMut(&[u8])) -> Result<()> {
    let snapshot = store.snapshot()?;
    if let Some(selected) = head(&snapshot, schema)? {
        visit(&snapshot, schema, &selected, chunk)?;
    }
    Ok(())
}

fn erase(store: &kv::Store, schema: &Schema, first: i64, end: i64) -> Result<()> {
    let mut start = Bound::Included(key(schema, first)?);
    let end = Bound::Excluded(key(schema, end)?);
    loop {
        let mut write = store.begin()?;
        let keys = {
            let mut rows = write.scan(kv::Range {
                start,
                end: end.clone(),
            })?;
            (0..BATCH)
                .map_while(|_| rows.next_key())
                .collect::<kv::Result<Vec<_>>>()?
        };
        let Some(last) = keys.last() else {
            return Ok(());
        };
        start = Bound::Excluded(last.clone());
        for key in keys {
            write.delete(&key)?;
        }
        write.commit()?;
    }
}

fn put(
    write: &mut kv::Transaction<'_>,
    schema: &Schema,
    chunk: i64,
    lsn: i64,
    payload: &[u8],
) -> Result<()> {
    let row = [
        Cell::Integer(chunk),
        Cell::Integer(lsn),
        Cell::Blob(payload.to_vec()),
    ];
    write.put(&schema.row_key(&row)?, &records::encode(&row)?)?;
    Ok(())
}

/// The caller serializes checkpoint publishers for this metadata store.
/// A reader sees either the complete old image or the complete new one.
pub(crate) fn publish(
    store: &kv::Store,
    schema: &Schema,
    lsn: u64,
    image: &[u8],
    refresh_at_same_lsn: bool,
    after_first_batch: impl FnOnce(),
) -> Result<Publication> {
    let lsn = i64::try_from(lsn).map_err(|_| Error::Invalid)?;
    if image.is_empty()
        || image.len() > i64::MAX as usize
        || image.len().div_ceil(CHUNK) as u64 > SLOT as u64
    {
        return Err(Error::Invalid);
    }
    let snapshot = store.snapshot()?;
    let previous = head(&snapshot, schema)?;
    let previous_first = previous.as_ref().map_or(0, |head| head.first);
    let first = if previous_first == 0 { SLOT } else { 0 };
    if let Some(previous) = &previous {
        if previous.lsn > lsn {
            return Ok(if refresh_at_same_lsn {
                Publication::Superseded
            } else {
                Publication::Current
            });
        }
        if previous.lsn == lsn {
            if !refresh_at_same_lsn {
                return Ok(Publication::Current);
            }
            let mut input = Some(image);
            visit(&snapshot, schema, previous, |chunk| {
                input = input.and_then(|input| input.strip_prefix(chunk));
            })?;
            if input.is_some_and(<[u8]>::is_empty) {
                drop(snapshot);
                return Ok(Publication::Published {
                    cleanup: erase(store, schema, first, first + SLOT),
                });
            }
        }
    }
    drop(snapshot);

    let mut next = first;
    let mut after_first_batch = Some(after_first_batch);
    for batch in image.chunks(BATCH * CHUNK) {
        let mut write = store.begin()?;
        for chunk in batch.chunks(CHUNK) {
            put(&mut write, schema, next, lsn, chunk)?;
            next += 1;
        }
        write.commit()?;
        if let Some(observer) = after_first_batch.take() {
            observer();
        }
    }

    erase(store, schema, next, first + SLOT)?;
    let mut payload = [0; 16];
    payload[..8].copy_from_slice(&first.to_be_bytes());
    payload[8..].copy_from_slice(&(image.len() as i64).to_be_bytes());
    let mut write = store.begin()?;
    put(&mut write, schema, HEAD, lsn, &payload)?;
    write.commit()?;
    Ok(Publication::Published {
        cleanup: erase(store, schema, previous_first, previous_first + SLOT),
    })
}
