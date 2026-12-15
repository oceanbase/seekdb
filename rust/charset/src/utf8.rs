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

use crate::EncodingError;

pub(super) fn decode(bytes: &[u8]) -> Result<&str, EncodingError> {
    std::str::from_utf8(bytes).map_err(|e| EncodingError::InvalidInput {
        valid_up_to: e.valid_up_to(),
    })
}

pub(super) fn first_width(bytes: &[u8]) -> Option<usize> {
    let width = match *bytes.first()? {
        0..=0x7f => return Some(1),
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    std::str::from_utf8(bytes.get(..width)?).ok().map(|_| width)
}

pub(super) fn prefix(bytes: &[u8], limit: usize) -> Result<&[u8], EncodingError> {
    let part = &bytes[..limit.min(bytes.len())];
    match std::str::from_utf8(part) {
        Ok(_) => Ok(part),
        Err(e) if e.error_len().is_none() && first_width(&bytes[e.valid_up_to()..]).is_some() => {
            Ok(&bytes[..e.valid_up_to()])
        }
        Err(e) => Err(EncodingError::InvalidInput {
            valid_up_to: e.valid_up_to(),
        }),
    }
}

pub(super) fn trim_end_spaces(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_suffix(b" ") {
        bytes = rest;
    }
    bytes
}

pub(super) fn append_spaces(out: &mut Vec<u8>, n: usize) -> Result<(), EncodingError> {
    out.try_reserve(n).map_err(|_| EncodingError::Capacity)?;
    out.resize(out.len() + n, b' ');
    Ok(())
}

/// Decode a single character for the SQL character-width functions.
pub fn decode_utf8(bytes: &[u8]) -> Option<(u32, usize)> {
    let lead = *bytes.first()?;
    let (width, min, max) = match lead {
        0..=0x7f => return Some((u32::from(lead), 1)),
        0xc2..=0xdf => (2, 0x80, 0xbf),
        0xe0 => (3, 0xa0, 0xbf),
        0xe1..=0xef => (3, 0x80, 0xbf),
        0xf0 => (4, 0x90, 0xbf),
        0xf1..=0xf3 => (4, 0x80, 0xbf),
        0xf4 => (4, 0x80, 0x8f),
        _ => return None,
    };
    let tail = bytes.get(1..width)?;
    if !(min..=max).contains(&tail[0]) {
        return None;
    }
    let mut code = u32::from(lead & (0x7f >> width));
    for &byte in tail {
        if byte & 0xc0 != 0x80 {
            return None;
        }
        code = (code << 6) | u32::from(byte & 0x3f);
    }
    Some((code, width))
}

/// Count each malformed byte as one character when advancing through legacy SQL byte strings.
pub fn utf8_character_widths(mut bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let width = decode_utf8(bytes).map_or(1, |(_, width)| width);
        bytes = &bytes[width..];
        Some(width)
    })
}
