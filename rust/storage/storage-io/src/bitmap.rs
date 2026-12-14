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

//! Durable pages and temporary reservations have disjoint owners. Only
//! committed bitmaps can enter this cache, including after a cache miss.
use crate::{extents::FreeSpace, BlockError};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

pub const SHARD_PAGES: usize = 32768;
pub const BITMAP_BYTES: usize = SHARD_PAGES / 8;
const CACHE_SHARDS: usize = (1 << 20) / BITMAP_BYTES;

pub fn space_checksum(seed: u64, data: &[u8]) -> u64 {
    checksum::crc32c(seed, data)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    used: u16,
    first: u16,
    high: u16,
    longest: u16,
    checksum: u64,
}

impl Summary {
    pub fn encode(self) -> [u8; 16] {
        let mut out = [0; 16];
        for (chunk, n) in
            out.chunks_exact_mut(2)
                .zip([self.used, self.first, self.high, self.longest])
        {
            chunk.copy_from_slice(&n.to_le_bytes());
        }
        out[8..].copy_from_slice(&self.checksum.to_le_bytes());
        out
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, BlockError> {
        if bytes.len() != 16 {
            return Err(BlockError::InvalidHeader);
        }
        let get = |i| u16::from_le_bytes(bytes[i..i + 2].try_into().unwrap());
        let s = Self {
            used: get(0),
            first: get(2),
            high: get(4),
            longest: get(6),
            checksum: u64::from_le_bytes(bytes[8..].try_into().unwrap()),
        };
        if s.used == 0
            || s.high as usize > SHARD_PAGES
            || s.used > s.high
            || s.first > s.used
            || s.longest as usize > SHARD_PAGES - s.used as usize
        {
            return Err(BlockError::InvalidHeader);
        }
        Ok(s)
    }
    pub fn high(self) -> usize {
        self.high as usize
    }
    pub fn used(self) -> usize {
        self.used as usize
    }
}

#[derive(Clone)]
pub struct Bitmap(Box<[u8; BITMAP_BYTES]>);
impl Bitmap {
    pub fn empty() -> Self {
        Self(Box::new([0; BITMAP_BYTES]))
    }
    pub fn decode(data: Vec<u8>) -> Result<Self, BlockError> {
        Ok(Self(
            data.into_boxed_slice()
                .try_into()
                .map_err(|_| BlockError::InvalidHeader)?,
        ))
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0[..]
    }
    pub fn occupied(&self, page: usize) -> bool {
        self.0[page / 8] & (1 << (page % 8)) != 0
    }
    pub fn change(&mut self, start: usize, end: usize, allocate: bool) -> Result<(), BlockError> {
        if start >= end || end > SHARD_PAGES {
            return Err(BlockError::InvalidHeader);
        }
        for i in start..end {
            if self.occupied(i) == allocate {
                return Err(BlockError::InvalidHeader);
            }
            self.0[i / 8] ^= 1 << (i % 8);
        }
        Ok(())
    }
    fn first_fit(&self, mut start: usize, stop: usize, pages: usize) -> Option<usize> {
        while start + pages <= stop {
            let word = start / 64 * 8;
            let bits =
                u64::from_le_bytes(self.0[word..word + 8].try_into().unwrap()) >> (start % 64);
            if bits & 1 != 0 {
                start += bits.trailing_ones() as usize;
                continue;
            }
            let check = (64 - start % 64).min(pages);
            if (bits.trailing_zeros() as usize) < check {
                start += bits.trailing_zeros() as usize + 1;
                continue;
            }
            match (start + check..start + pages).find(|&i| self.occupied(i)) {
                Some(taken) => start = taken + 1,
                None => return Some(start),
            }
        }
        None
    }
    pub fn summary(&self) -> Summary {
        let mut s = Summary {
            used: 0,
            first: 0,
            high: 0,
            longest: 0,
            checksum: space_checksum(0, self.bytes()),
        };
        let mut run = 0u16;
        for (i, b) in self.bytes().chunks_exact(8).enumerate() {
            let mut bits = u64::from_le_bytes(b.try_into().unwrap());
            let base = (i * 64) as u16;
            s.used += bits.count_ones() as u16;
            if bits != 0 {
                s.high = base + 64 - bits.leading_zeros() as u16;
            }
            if s.first == base {
                s.first += bits.trailing_ones() as u16;
            }
            if bits == u64::MAX {
                run = 0;
                continue;
            }
            let mut left = 64;
            while left > 0 {
                let zeros = bits.trailing_zeros().min(left);
                run += zeros as u16;
                s.longest = s.longest.max(run);
                left -= zeros;
                if left == 0 {
                    break;
                }
                run = 0;
                bits >>= zeros;
                let ones = bits.trailing_ones();
                bits = bits.checked_shr(ones).unwrap_or(0);
                left -= ones;
            }
        }
        s
    }
}

pub(super) type Loader = Arc<dyn Fn(usize) -> Result<Bitmap, BlockError> + Send + Sync>;
pub(super) struct Map {
    pub summaries: BTreeMap<usize, Summary>,
    pub loader: Loader,
    pub version: u64,
    pub used: usize,
    cache: VecDeque<(usize, Bitmap)>,
}

pub(super) enum Fit {
    Found(usize),
    Load(usize),
    Full,
}
impl Map {
    pub fn new(summaries: BTreeMap<usize, Summary>, loader: Loader) -> Self {
        let used = summaries.values().map(|s| s.used()).sum();
        Self {
            summaries,
            loader,
            version: 0,
            used,
            cache: VecDeque::new(),
        }
    }
    pub fn high(&self) -> usize {
        self.summaries
            .last_key_value()
            .map_or(1, |(&n, s)| n * SHARD_PAGES + s.high())
    }
    pub fn remember(&mut self, n: usize, b: Bitmap) {
        if let Some(i) = self.cache.iter().position(|(k, _)| *k == n) {
            self.cache.remove(i);
        }
        self.cache.push_front((n, b));
        self.cache.truncate(CACHE_SHARDS);
    }
    pub fn install(&mut self, n: usize, s: Summary, b: Bitmap) {
        self.version += 1;
        if let Some(old) = self.summaries.remove(&n) {
            self.used -= old.used()
        }
        if s.used() != 0 {
            self.used += s.used();
            self.summaries.insert(n, s);
        }
        self.remember(n, b);
    }
    pub fn find(&self, free: &FreeSpace, pages: usize, from: usize) -> Fit {
        for (&begin, &end) in &free.ranges {
            let mut start = begin.max(from);
            while start + pages <= end {
                let n = start / SHARD_PAGES;
                let base = n * SHARD_PAGES;
                let stop = end.min(base + SHARD_PAGES);
                if start + pages <= stop {
                    let Some(s) = self.summaries.get(&n) else {
                        return Fit::Found(start);
                    };
                    start = start.max(base + s.first as usize);
                    // Page zero belongs to the file header and cannot satisfy a fit.
                    if (n != 0 || s.first != 0 || s.used() < SHARD_PAGES - 1)
                        && s.longest as usize >= pages
                        && start + pages <= stop
                    {
                        let Some((_, bits)) = self.cache.iter().find(|(k, _)| *k == n) else {
                            return Fit::Load(n);
                        };
                        if let Some(at) = bits.first_fit(start - base, stop - base, pages) {
                            return Fit::Found(base + at);
                        }
                    }
                }
                start = stop;
            }
        }
        Fit::Full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_and_summaries_follow_an_independent_page_map() {
        let mut bits = Bitmap::empty();
        let mut oracle = vec![false; SHARD_PAGES];
        let mut rng = 1729u64;
        for _ in 0..256 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let i = (rng >> 16) as usize % SHARD_PAGES;
            let n = (1 + rng as usize % 197).min(SHARD_PAGES - i);
            let set = !oracle[i];
            for (j, v) in oracle.iter_mut().enumerate().skip(i).take(n) {
                if *v != set {
                    bits.change(j, j + 1, set).unwrap();
                    *v = set;
                }
            }
            let s = bits.summary();
            assert_eq!(Summary::decode(&s.encode()).unwrap(), s);
            assert_eq!(s.used(), oracle.iter().filter(|&&v| v).count());
            assert_eq!(
                s.high(),
                oracle.iter().rposition(|&v| v).map_or(0, |p| p + 1)
            );
            assert_eq!(
                s.longest as usize,
                oracle.split(|&v| v).map(|r| r.len()).max().unwrap()
            );
            let mut free = FreeSpace::default();
            free.release(1, SHARD_PAGES);
            let mut map = Map::new(BTreeMap::new(), Arc::new(|_| unreachable!()));
            map.install(0, s, bits.clone());
            let want = oracle[1..]
                .windows(n)
                .position(|w| !w.contains(&true))
                .map(|p| p + 1);
            let got = match map.find(&free, n, 0) {
                Fit::Found(p) => Some(p),
                Fit::Full => None,
                _ => panic!(),
            };
            assert_eq!(got, want);
        }
    }
}
