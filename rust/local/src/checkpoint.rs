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
const CHUNK: usize = 1024 * 1024;

struct Head {
    lsn: i64,
    size: usize,
}

pub enum Publication {
    Current,
    Superseded,
    Published,
}

fn key(schema: &Schema, chunk: i64) -> Result<Vec<u8>> {
    schema.row_key(&[
        Cell::Integer(chunk),
        Cell::Integer(0),
        Cell::Blob(Vec::new()),
    ])
}

fn corrupt() -> Error {
    Error::Storage(kv_api::Error::Corrupt("invalid transaction checkpoint"))
}

fn record(schema: &Schema, bytes: &[u8], expected: i64) -> Result<(i64, Vec<u8>)> {
    let row = records::decode(schema, bytes)?;
    let [
        Cell::Integer(chunk),
        Cell::Integer(lsn),
        Cell::Blob(payload),
    ] = <[Cell; 3]>::try_from(row).map_err(|_| corrupt())?
    else {
        return Err(corrupt());
    };
    if chunk != expected || lsn < 0 {
        return Err(corrupt());
    }
    Ok((lsn, payload))
}

fn head(snapshot: &kv_api::Snapshot, schema: &Schema) -> Result<Option<Head>> {
    let Some(bytes) = snapshot.get(&key(schema, HEAD)?)? else {
        return Ok(None);
    };
    let (lsn, payload) = record(schema, &bytes, HEAD)?;
    let size = i64::from_be_bytes(payload.try_into().map_err(|_| corrupt())?);
    let size = usize::try_from(size).map_err(|_| corrupt())?;
    if size == 0 {
        return Err(corrupt());
    }
    Ok(Some(Head { lsn, size }))
}

fn visit(
    snapshot: &kv_api::Snapshot,
    schema: &Schema,
    selected: &Head,
    mut chunk: impl FnMut(&[u8]),
) -> Result<()> {
    let end = selected.size.div_ceil(CHUNK) as i64;
    let mut rows = snapshot.scan(kv_api::Range {
        start: Bound::Included(key(schema, 0)?),
        end: Bound::Excluded(key(schema, end)?),
    })?;
    let mut remaining = selected.size;
    for next in 0..end {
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

pub fn read(store: &dyn kv_api::Backend, schema: &Schema, chunk: impl FnMut(&[u8])) -> Result<()> {
    let snapshot = store.snapshot()?;
    if let Some(selected) = head(&snapshot, schema)? {
        visit(&snapshot, schema, &selected, chunk)?;
    }
    Ok(())
}

fn put(
    write: &mut kv_api::Transaction<'_>,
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
pub fn publish(
    store: &dyn kv_api::Backend,
    schema: &Schema,
    lsn: u64,
    image: &[u8],
    refresh_at_same_lsn: bool,
    before_commit: impl FnOnce(),
) -> Result<Publication> {
    let lsn = i64::try_from(lsn).map_err(|_| Error::Invalid)?;
    if image.is_empty() || i64::try_from(image.len()).is_err() {
        return Err(Error::Invalid);
    }
    let snapshot = store.snapshot()?;
    let previous = head(&snapshot, schema)?;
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
                return Ok(Publication::Published);
            }
        }
    }
    drop(snapshot);

    let mut write = store.begin()?;
    for (index, chunk) in image.chunks(CHUNK).enumerate() {
        put(&mut write, schema, index as i64, lsn, chunk)?;
    }
    if let Some(previous) = previous {
        for index in image.len().div_ceil(CHUNK)..previous.size.div_ceil(CHUNK) {
            write.delete(&key(schema, index as i64)?)?;
        }
    }
    put(
        &mut write,
        schema,
        HEAD,
        lsn,
        &(image.len() as i64).to_be_bytes(),
    )?;
    before_commit();
    write.commit()?;
    Ok(Publication::Published)
}
