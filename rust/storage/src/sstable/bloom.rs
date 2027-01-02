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

//! One optional Bloom filter per child, covered by the macro directory checksum.
//! Hash the escaped row prefix, including its terminator, without MVCC suffixes.

pub(super) fn prefix(key: &[u8]) -> Option<&[u8]> {
    let end = key.get(9..)?.windows(2).position(|pair| pair == [0, 0])?;
    Some(&key[..9 + end + 2])
}

/// A first-row probe can also be an arbitrary interval (e.g. during merge).
/// Only a bound within one row and its exclusive row end prove a point lookup.
pub(super) fn point_prefix<'a>(lo: &'a [u8], end: &[u8]) -> Option<&'a [u8]> {
    let row = prefix(lo)?;
    let (1, upper) = end.split_last()? else {
        return None;
    };
    (upper == &row[..row.len() - 1]).then_some(row)
}

fn positions(row: &[u8], bytes: usize) -> impl Iterator<Item = usize> {
    let hash = checksum::crc32c(0, row) as u32;
    let step = hash.rotate_right(15) | 1;
    (0..6).map(move |i| hash.wrapping_add(step.wrapping_mul(i)) as usize & (bytes * 8 - 1))
}

pub(super) struct Builder(Vec<u8>);

impl Builder {
    pub fn new(rows: usize) -> Self {
        // An odd step visits every bit in a power-of-two filter.
        Self(vec![0; (rows * 10).div_ceil(8).next_power_of_two().max(8)])
    }

    pub fn add(&mut self, key: &[u8]) {
        let Some(row) = prefix(key) else {
            // Generic flat macroblocks need not contain physical row keys.
            self.0.clear();
            return;
        };
        self.add_prefix(row);
    }

    pub fn add_prefix(&mut self, row: &[u8]) {
        if !self.0.is_empty() {
            for bit in positions(row, self.0.len()) {
                self.0[bit / 8] |= 1 << (bit % 8);
            }
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(super) fn may_contain(bits: &[u8], row: &[u8]) -> bool {
    bits.is_empty() || positions(row, bits.len()).all(|bit| bits[bit / 8] & (1 << (bit % 8)) != 0)
}
