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

/// Borrow text from a format with a fixed UTF-8 encoding. For SQL text,
/// use the character set declared by its collation.
pub fn decode(bytes: &[u8]) -> Result<&str, EncodingError> {
    std::str::from_utf8(bytes).map_err(|e| EncodingError::InvalidInput {
        valid_up_to: e.valid_up_to(),
    })
}

/// Validate an owned UTF-8 buffer without copying the bytes.
pub fn decode_owned(bytes: Vec<u8>) -> Result<String, EncodingError> {
    String::from_utf8(bytes).map_err(|e| EncodingError::InvalidInput {
        valid_up_to: e.utf8_error().valid_up_to(),
    })
}

/// Validate one scalar without decoding a code point or scanning the rest.
/// The lead-specific ranges exclude overlong forms, surrogates and > U+10FFFF.
#[inline]
pub(super) fn first_width(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0..=0x7f, ..] => Some(1),
        [0xc2..=0xdf, 0x80..=0xbf, ..] => Some(2),
        [0xe0, 0xa0..=0xbf, 0x80..=0xbf, ..]
        | [0xe1..=0xec | 0xee..=0xef, 0x80..=0xbf, 0x80..=0xbf, ..]
        | [0xed, 0x80..=0x9f, 0x80..=0xbf, ..] => Some(3),
        [0xf0, 0x90..=0xbf, 0x80..=0xbf, 0x80..=0xbf, ..]
        | [0xf1..=0xf3, 0x80..=0xbf, 0x80..=0xbf, 0x80..=0xbf, ..]
        | [0xf4, 0x80..=0x8f, 0x80..=0xbf, 0x80..=0xbf, ..] => Some(4),
        _ => None,
    }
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
