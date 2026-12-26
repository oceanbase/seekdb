// Copyright (c) 2026 OceanBase.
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

//! Stored major column sums, ordered by descending snapshot version.

use std::ops::Bound;
use transaction::TabletId;

use super::{metadata::Key, Error, PhysicalTablet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MajorColumnSum {
    pub version: u64,
    pub column: u32,
    pub sum: u128,
}

impl MajorColumnSum {
    pub(crate) const SIZE: usize = 28;

    pub(crate) fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.version.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.column.to_be_bytes());
        bytes[12..].copy_from_slice(&self.sum.to_be_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| Error::Corrupt)?;
        let version = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let column = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let sum = u128::from_be_bytes(bytes[12..].try_into().unwrap());
        if version == 0 || column == 0 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            version,
            column,
            sum,
        })
    }
}

impl PhysicalTablet {
    pub(crate) fn major_sums(
        &self,
        upper: u64,
    ) -> Result<impl Iterator<Item = Result<MajorColumnSum, Error>> + '_, Error> {
        let range = crate::kv::Range {
            start: Bound::Included(sum_key(self.tablet, upper.min(self.flushed_through()))),
            ..crate::kv::Range::prefix(&Key::MajorSum.for_tablet(self.tablet))
        };
        Ok(self.snapshot.scan(range)?.map(|row| {
            let (key, value) = row?;
            let stat = MajorColumnSum::decode(&value)?;
            if key != sum_key(self.tablet, stat.version) {
                return Err(Error::Corrupt);
            }
            Ok(stat)
        }))
    }
}

pub(crate) fn sum_key(tablet: TabletId, version: u64) -> Vec<u8> {
    let mut key = Key::MajorSum.for_tablet(tablet).to_vec();
    key.extend_from_slice(&(!version).to_be_bytes());
    key
}
