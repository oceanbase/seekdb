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

use crate::sstable::micro_block;
use storage_row::TabletId;

pub fn row_namespace(tablet: TabletId) -> [u8; 9] {
    let mut key = [1; 9];
    key[1..].copy_from_slice(&tablet.0.to_be_bytes());
    key
}

pub fn row_prefix(tablet: TabletId, row: &[u8]) -> Vec<u8> {
    let namespace = row_namespace(tablet);
    let escaped = row.iter().filter(|&&byte| byte == 0).count();
    // Reserve the terminator and the version suffix used by physical keys.
    let mut key = Vec::with_capacity(namespace.len() + row.len() + escaped + 2 + 8);
    key.extend_from_slice(&namespace);
    for &byte in row {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
    key.extend_from_slice(&[0, 0]);
    key
}

/// The exclusive upper bound of all physical versions of a logical row.
pub fn row_end(tablet: TabletId, row: &[u8]) -> Vec<u8> {
    into_row_end(row_prefix(tablet, row))
}

/// Inclusive start at the snapshot version and exclusive end of this logical key.
pub fn row_point_bounds(tablet: TabletId, row: &[u8], version: u64) -> (Vec<u8>, Vec<u8>) {
    let mut start = row_prefix(tablet, row);
    let end = into_row_end(start.clone());
    start.extend_from_slice(&(!version).to_be_bytes());
    (start, end)
}

fn into_row_end(mut end: Vec<u8>) -> Vec<u8> {
    *end.last_mut().unwrap() = 1;
    end
}

pub fn append_pending_identity(key: &mut Vec<u8>, transaction: storage_row::TxId, sequence: u64) {
    key.extend_from_slice(&[0; 8]);
    key.extend_from_slice(&transaction.0.to_be_bytes());
    key.extend_from_slice(&(!sequence).to_be_bytes());
}

pub fn decode_key(
    key: &[u8],
) -> Result<(Vec<u8>, storage_row::FrozenRowVersion), micro_block::Error> {
    let mut bytes = Vec::new();
    let version = append_decoded_key(key, &mut bytes)?;
    Ok((bytes, version))
}

pub(super) fn append_decoded_key(
    encoded: &[u8],
    key: &mut Vec<u8>,
) -> Result<storage_row::FrozenRowVersion, micro_block::Error> {
    let mut encoded_key = encoded.get(9..).ok_or(micro_block::Error::InvalidData)?.iter();
    loop {
        match encoded_key.next().copied() {
            Some(0) => match encoded_key.next().copied() {
                Some(0) => break,
                Some(255) => key.push(0),
                _ => return Err(micro_block::Error::InvalidData),
            },
            Some(byte) => key.push(byte),
            None => return Err(micro_block::Error::InvalidData),
        }
    }
    let bytes = encoded_key.as_slice();
    let version = match bytes.len() {
        8 => {
            let version = !u64::from_be_bytes(bytes.try_into().unwrap());
            if version == 0 {
                return Err(micro_block::Error::InvalidData);
            }
            storage_row::FrozenRowVersion::Committed { version }
        }
        16 => {
            let version = !u64::from_be_bytes(bytes[..8].try_into().unwrap());
            let sequence = !u64::from_be_bytes(bytes[8..].try_into().unwrap());
            if matches!(version, 0 | u64::MAX) || sequence == 0 {
                return Err(micro_block::Error::InvalidData);
            }
            storage_row::FrozenRowVersion::Resolved { version, sequence }
        }
        24 if bytes[..8] == [0; 8] => {
            let transaction =
                storage_row::TxId(u64::from_be_bytes(bytes[8..16].try_into().unwrap()));
            let sequence = !u64::from_be_bytes(bytes[16..].try_into().unwrap());
            if transaction.0 == 0 || sequence == 0 {
                return Err(micro_block::Error::InvalidData);
            }
            storage_row::FrozenRowVersion::Pending {
                transaction,
                sequence,
            }
        }
        _ => return Err(micro_block::Error::InvalidData),
    };
    Ok(version)
}
