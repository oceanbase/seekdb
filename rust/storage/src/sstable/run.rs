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

//! Compression and prefix filtering for sorted batches of index rows.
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

// A non-null, fixed-width index component occupies a marker and eight
// bytes. Variable-width keys can use the same filter whenever the entire
// scan is confined to a single bucket. Shorter prefixes stay unfiltered.
const WIDTH: usize = 9;
const MAX_LOG_BYTES: u8 = 16;

#[derive(Clone, Copy)]
pub struct Prefix([u8; WIDTH]);

impl Prefix {
    /// The end can also be the exclusive successor with trailing FFs
    /// removed. An inclusive successor could match a different bucket.
    pub fn for_range(lower: std::ops::Bound<&[u8]>, upper: std::ops::Bound<&[u8]>) -> Option<Self> {
        use std::ops::Bound::*;
        let (Included(lo) | Excluded(lo)) = lower else {
            return None;
        };
        let prefix = *lo.first_chunk::<WIDTH>()?;
        match upper {
            Included(hi) | Excluded(hi) if hi.starts_with(&prefix) => Some(Self(prefix)),
            Excluded(hi) => {
                let last = prefix.iter().rposition(|&b| b != u8::MAX)?;
                let (&end, common) = hi.split_last()?;
                (common == &prefix[..last] && end == prefix[last] + 1).then_some(Self(prefix))
            }
            _ => None,
        }
    }

    pub fn may_match(self, table: &super::Sstable) -> bool {
        super::bloom::may_contain(&table.run_filter, &self.0)
    }
}

// Count distinct consecutive prefixes, not postings. A frequent term can
// have thousands of locators in the same run.
pub(super) fn filter(rows: &[(&[u8], &[u8])]) -> Vec<u8> {
    let prefixes = || {
        let mut previous = None;
        rows.iter().filter_map(move |(key, _)| {
            let prefix = key.get(..WIDTH)?;
            (previous.replace(prefix) != Some(prefix)).then_some(prefix)
        })
    };
    let count = prefixes().count();
    if count == 0 || count > (1 << MAX_LOG_BYTES) * 8 / 10 {
        return Vec::new();
    }
    let mut bits = super::bloom::Builder::new(count);
    for prefix in prefixes() {
        bits.add_prefix(prefix);
    }
    bits.into_bytes()
}

// A zero exponent means absent. Nonempty filters have power-of-two sizes.
pub(super) fn filter_len(log: u8) -> Result<usize> {
    match log {
        0 => Ok(0),
        3..=MAX_LOG_BYTES => Ok(1 << log),
        _ => Err(InvalidData.into()),
    }
}
