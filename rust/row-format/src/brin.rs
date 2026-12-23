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

//! Min/max summaries use the same ordered integer encoding as tuple keys.
//! SeekDB tablets have no heap blocks. Use fixed logical blocks of hidden
//! row ids so inserts and deletes never shift another row between ranges.
use crate::Error;
use std::collections::BTreeMap;

pub const PAGES_PER_RANGE: u64 = 128;
const ROWS_PER_PAGE: u64 = 256;

pub fn range_id(primary: &[u8]) -> Result<u64, Error> {
    let id = u64::from_be_bytes(primary.try_into().map_err(|_| Error::InvalidRow)?) ^ (1 << 63);
    Ok(id.saturating_sub(1) / (ROWS_PER_PAGE * PAGES_PER_RANGE))
}

#[derive(Default, Debug)]
pub struct Summaries(BTreeMap<u64, Bounds>);

#[derive(Default, Debug)]
struct Bounds {
    has_null: bool,
    span: Option<(u64, u64)>,
}

impl Summaries {
    pub fn add(&mut self, primary: &[u8], key: &[u8]) -> Result<(), Error> {
        let bounds = self.0.entry(range_id(primary)?).or_default();
        match key.strip_suffix(primary).ok_or(Error::InvalidRow)? {
            [1] => bounds.has_null = true,
            [0, value @ ..] => {
                let n = u64::from_be_bytes(value.try_into().map_err(|_| Error::InvalidRow)?);
                let (min, max) = bounds.span.get_or_insert((n, n));
                *min = (*min).min(n);
                *max = (*max).max(n);
            }
            _ => return Err(Error::InvalidRow),
        }
        Ok(())
    }

    pub fn entries(self) -> impl Iterator<Item = ([u8; 8], [u8; 17])> {
        self.0.into_iter().map(|(range, bounds)| {
            let mut bytes = [0; 17];
            bytes[0] = u8::from(bounds.has_null);
            if let Some((lo, hi)) = bounds.span {
                bytes[0] |= 2;
                bytes[1..9].copy_from_slice(&lo.to_be_bytes());
                bytes[9..].copy_from_slice(&hi.to_be_bytes());
            }
            (range.to_be_bytes(), bytes)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key;

    #[test]
    fn ranges_keep_order_and_nulls() {
        let mut summaries = Summaries::default();
        for (id, value) in [(1, Some(10)), (2, Some(-4)), (32768, None), (32769, None)] {
            let mut encoded = vec![u8::from(value.is_none())];
            if let Some(value) = value {
                encoded.extend(key(value));
            }
            encoded.extend(key(id));
            summaries.add(&key(id), &encoded).unwrap();
        }
        let entries: Vec<_> = summaries.entries().collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].1[0], 3);
        assert_eq!(entries[0].1[1..9], key(-4));
        assert_eq!(entries[0].1[9..], key(10));
        assert_eq!(entries[1].1[0], 1);
    }
}
