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

//! Optional compression of a sorted batch of length-prefixed index rows.
//! The caller's record header stays readable without decompressing the batch.

use super::{micro_block::Error::InvalidData, Result};
use compression::zstd;
use std::borrow::Cow;

// A zero key length cannot start a valid uncompressed row.
const FRAME: [u8; 4] = [0; 4];

/// Keep small and poorly compressible runs in the caller's original buffer.
pub fn pack(header: &[u8], rows: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(rows.len()).ok()?;
    if len < 4096 {
        return None;
    }
    let mut frame = Vec::with_capacity(header.len() + rows.len() * 7 / 8);
    frame.extend_from_slice(header);
    frame.extend_from_slice(&FRAME);
    frame.extend_from_slice(&len.to_be_bytes());
    let start = frame.len();
    frame.resize(header.len() + rows.len() * 7 / 8, 0);
    let size = zstd::compress(rows, &mut frame[start..]).ok()?;
    frame.truncate(start + size);
    Some(frame)
}

/// Pass the batch without its record header. Check the output bound before
/// allocating, then require the actual frame size to match the declaration.
pub fn unpack(rows: &[u8], limit: usize) -> Result<Cow<'_, [u8]>> {
    if rows.len() > limit {
        return Err(InvalidData.into());
    }
    let Some(frame) = rows.strip_prefix(&FRAME) else {
        return Ok(Cow::Borrowed(rows));
    };
    let (size, compressed) = frame.split_first_chunk().ok_or(InvalidData)?;
    let len = u32::from_be_bytes(*size) as usize;
    if !(4096..=limit).contains(&len) {
        return Err(InvalidData.into());
    }
    let mut decoded = vec![0; len];
    let written = zstd::decompress(compressed, &mut decoded[..]).map_err(|_| InvalidData)?;
    if written != len {
        return Err(InvalidData.into());
    }
    Ok(Cow::Owned(decoded))
}
