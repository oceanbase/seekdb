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

use std::{
    num::NonZeroUsize,
    ops::Bound,
    sync::{Arc, TryLockError, Weak},
    time::Instant,
};

use transaction::{TabletId, visit_column_row};

use crate::{Error, PhysicalTablet, TabletStore, committed_scan::CommittedScan, prefix};

pub(crate) const MAJOR_SUM_KEY: u8 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MajorColumnSum {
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

pub struct MajorSumBuild {
    store: Weak<TabletStore>,
    physical: PhysicalTablet,
    scan: CommittedScan,
    total: MajorColumnSum,
    scanned: bool,
}

impl TabletStore {
    /// Pin the published physical rows at the requested major cutoff.
    /// An installed sum for the same cutoff needs no rebuild.
    pub fn start_major_sum(
        self: &Arc<Self>,
        tablet: TabletId,
        version: u64,
        column: u32,
    ) -> Result<Option<MajorSumBuild>, Error> {
        if version == 0 || column == 0 {
            return Err(Error::InvalidExport);
        }
        let physical = self.pin(tablet)?;
        if let Some(installed) = physical.major_sum(version)? {
            if installed.version == version {
                return if installed.column == column {
                    Ok(None)
                } else {
                    Err(Error::StaleRoot)
                };
            }
        }
        if physical.published_through() < version {
            return Err(Error::CutoffPending);
        }
        physical.check_history(version)?;
        Ok(Some(MajorSumBuild {
            store: Arc::downgrade(self),
            physical,
            scan: CommittedScan::default(),
            total: MajorColumnSum {
                version,
                column,
                sum: 0,
            },
            scanned: false,
        }))
    }

    /// Give a major round bounded work without retaining a snapshot per tablet.
    /// A request can advance another tablet's pending sum before starting its own.
    pub fn schedule_major_sum(
        self: &Arc<Self>,
        tablet: TabletId,
        version: u64,
        column: u32,
        budget: NonZeroUsize,
        deadline: Instant,
    ) -> Result<bool, Error> {
        let mut slot = match self.major_sum_build.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Poisoned(_)) => return Err(kv::Error::Poisoned.into()),
        };
        if slot.is_none() {
            *slot = self.start_major_sum(tablet, version, column)?;
        }
        let Some(build) = slot.as_mut() else {
            return Ok(true);
        };
        let requested = build.physical.tablet == tablet
            && build.total.version == version
            && build.total.column == column;
        match build.advance(budget, deadline) {
            Ok(true) => {
                *slot = None;
                Ok(requested)
            }
            Ok(false) => Ok(false),
            Err(error) => {
                *slot = None;
                if requested { Err(error) } else { Ok(false) }
            }
        }
    }
}

impl MajorSumBuild {
    /// Finish in bounded steps. Publish the sum only after scanning the
    /// complete cutoff. A retry of the final write uses the same result.
    pub fn advance(&mut self, budget: NonZeroUsize, deadline: Instant) -> Result<bool, Error> {
        let tablet = self.physical.tablet;
        if !self.scanned {
            let total = &mut self.total;
            let mut remaining = budget.get();
            self.scanned = self.scan.visit(
                &self.physical.snapshot,
                tablet,
                total.version,
                &mut remaining,
                deadline,
                |row| {
                    let mut value = None;
                    visit_column_row(row, |column, bytes| {
                        if column == total.column {
                            value = Some(bytes);
                        }
                    })
                    .map_err(Error::Transaction)?;
                    if let Some(bytes) = value.ok_or(Error::UnsupportedRow)? {
                        let count =
                            u64::from_ne_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
                        total.sum = total
                            .sum
                            .checked_add(u128::from(count))
                            .ok_or(Error::Corrupt)?;
                    }
                    Ok(())
                },
            )?;
        }
        if !self.scanned || Instant::now() >= deadline {
            return Ok(false);
        }

        let store = self.store.upgrade().ok_or(Error::StaleRoot)?;
        let _guard = store.lock_publisher(tablet)?;
        let installed = store.pin(tablet)?;
        if installed.published_through() < self.total.version {
            return Err(Error::StaleRoot);
        }
        let key = sum_key(tablet, self.total.version);
        let encoded = self.total.encode();
        if let Some(existing) = installed.snapshot.get(&key)? {
            if existing != encoded {
                return Err(Error::StaleRoot);
            }
            return Ok(true);
        }
        let mut write = store.store.begin()?;
        write.put(&key, &encoded)?;
        // Keep the last major at or below the oldest readable snapshot.
        let mut obsolete = installed.major_sums(installed.history_floor)?;
        obsolete.next().transpose()?;
        for obsolete in obsolete.take(budget.get().min(64)) {
            write.delete(&sum_key(tablet, obsolete?.version))?;
        }
        write.commit()?;
        Ok(true)
    }
}

impl PhysicalTablet {
    pub fn major_sum(&self, version: u64) -> Result<Option<MajorColumnSum>, Error> {
        self.major_sums(version)?.next().transpose()
    }

    pub(crate) fn major_sums(
        &self,
        upper: u64,
    ) -> Result<impl Iterator<Item = Result<MajorColumnSum, Error>> + '_, Error> {
        let range = kv::Range {
            start: Bound::Included(sum_key(self.tablet, upper.min(self.published_through()))),
            ..kv::Range::prefix(&prefix(MAJOR_SUM_KEY, self.tablet))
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
    let mut key = prefix(MAJOR_SUM_KEY, tablet).to_vec();
    key.extend_from_slice(&(!version).to_be_bytes());
    key
}
