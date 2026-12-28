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

//! Backfill records in durable tablet metadata and external WAL effects.

use std::num::NonZeroU64;
use transaction::TabletId;

use super::Error;

const HEADER_SIZE: usize = 16;
pub(super) const MAX_BYTES: usize = 3 * 1024 * 1024;

/// A new build always gets a fresh tablet. The start record's commit
/// version cannot coincide with the commit of a foreground projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Baseline {
    pub tablet: TabletId,
    pub version: NonZeroU64,
}

impl Baseline {
    pub(crate) fn encode(self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0; HEADER_SIZE];
        bytes[..8].copy_from_slice(&self.tablet.0.to_be_bytes());
        bytes[8..].copy_from_slice(&self.version.get().to_be_bytes());
        bytes
    }

    pub(crate) fn decode(payload: &[u8], commit: u64) -> Result<(Self, &[u8]), Error> {
        if payload.len() > MAX_BYTES {
            return Err(Error::InvalidExport);
        }
        let (header, rows) = payload.split_at_checked(HEADER_SIZE).ok_or(Error::InvalidExport)?;
        let tablet = TabletId(u64::from_be_bytes(header[..8].try_into().unwrap()));
        let version = NonZeroU64::new(u64::from_be_bytes(header[8..].try_into().unwrap()))
            .ok_or(Error::InvalidExport)?;
        if tablet.0 == 0 || version.get() >= commit {
            return Err(Error::InvalidExport);
        }
        Ok((Self { tablet, version }, rows))
    }
}

pub(crate) fn encode_row(payload: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    payload.extend_from_slice(&(key.len() as u32).to_be_bytes());
    payload.extend_from_slice(&(value.len() as u32).to_be_bytes());
    payload.extend_from_slice(key);
    payload.extend_from_slice(value);
}

pub(crate) fn decode_rows(mut payload: &[u8]) -> Result<Vec<(&[u8], &[u8])>, Error> {
    let mut previous = &[][..];
    let mut rows = Vec::new();
    while !payload.is_empty() {
        let (lengths, tail) = payload.split_at_checked(8).ok_or(Error::InvalidExport)?;
        let key_len = u32::from_be_bytes(lengths[..4].try_into().unwrap()) as usize;
        let value_len = u32::from_be_bytes(lengths[4..].try_into().unwrap()) as usize;
        let (key, tail) = tail.split_at_checked(key_len).ok_or(Error::InvalidExport)?;
        let (value, rest) = tail.split_at_checked(value_len).ok_or(Error::InvalidExport)?;
        if key <= previous || !valid_lengths(key, value) {
            return Err(Error::InvalidExport);
        }
        rows.push((key, value));
        previous = key;
        payload = rest;
    }
    Ok(rows)
}

pub(super) fn valid_lengths(key: &[u8], value: &[u8]) -> bool {
    // Tablet prefix, separator, and version take 19 bytes. Zero bytes in
    // the logical key take two bytes in the physical key.
    key.len() <= super::MAX_ENCODED_KEY_BYTES - 19
        && key.len() + key.iter().filter(|&&byte| byte == 0).count() <= super::MAX_ENCODED_KEY_BYTES - 19
        && value.len() <= super::MAX_ROW_BYTES
}
