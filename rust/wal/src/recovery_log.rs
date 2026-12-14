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

//! WAL positions used to verify durable publications and replay a local checkpoint.

use std::collections::BTreeMap;

use crate::{BaseInfo, Error, LogEntry, Next, ReadRetention, RecoveryBounds, Stream};

/// The retained base and durable tail of one WAL during startup. The pin keeps
/// records used to verify installed data available until replay completes.
pub struct RecoveryLog<'a> {
    stream: &'a Stream,
    base: BaseInfo,
    bounds: RecoveryBounds,
    _retention: ReadRetention,
}

impl<'a> RecoveryLog<'a> {
    pub fn open(stream: &'a Stream) -> Result<Self, Error> {
        let retention = stream.retain_from_base()?;
        let bounds = stream.recovery_bounds()?;
        let base = stream.base_info(bounds.retained_lsn)?;
        Ok(Self { stream, base, bounds, _retention: retention })
    }

    /// Check (replay LSN, preceding SCN, owner) against this recovery snapshot.
    /// Return an offending owner so the caller can identify the bad publication.
    pub fn mismatched_publication<T>(
        &self,
        publications: impl IntoIterator<Item = (u64, u64, T)>,
    ) -> Result<Option<T>, Error> {
        // Many owners share a flush point. Keep only one representative per
        // pair, never masking conflicting SCNs at the same LSN.
        let mut retained = BTreeMap::new();
        for (lsn, scn, owner) in publications {
            if lsn < self.base.curr_lsn {
                // Only the preceding SCN at the retained base is still known.
                if scn > self.base.prev_scn {
                    return Ok(Some(owner));
                }
            } else if lsn > self.bounds.durable_end_lsn || scn > self.bounds.durable_end_scn {
                return Ok(Some(owner));
            } else {
                retained.entry((lsn, scn)).or_insert(owner);
            }
        }
        self.stream.mismatched_boundary(retained)
    }

    /// Apply entries from the verified checkpoint through the captured tail.
    /// Return the drained end LSN
    /// only after every callback has succeeded and the cursor reached it.
    pub fn replay_from<E: From<Error>>(
        &self,
        start: u64,
        mut apply: impl FnMut(LogEntry<'_>) -> Result<(), E>,
    ) -> Result<u64, E> {
        if start < self.base.curr_lsn {
            return Err(Error::OutLower.into());
        }
        let end = self.bounds.durable_end_lsn;
        if start > end {
            return Err(Error::OutUpper.into());
        }
        tracing::info!(start_lsn = start, end_lsn = end, "WAL replay range");
        if start == end {
            return Ok(end);
        }
        let mut cursor = self.stream.cursor(start, false);
        loop {
            match cursor.next(self.bounds.durable_end_scn)? {
                Next::Entry if cursor.end_lsn() <= end => {
                    apply(LogEntry {
                        lsn: cursor.lsn(), scn: cursor.scn(),
                        end_lsn: cursor.end_lsn(), payload: cursor.payload(),
                    })?;
                    if cursor.end_lsn() == end {
                        return Ok(end);
                    }
                }
                // The WAL may end in a padding record after an interrupted
                // multi-segment append. The entry cursor skips padding.
                Next::End if cursor.next_lsn() == end => return Ok(end),
                _ => return Err(Error::Partial.into()),
            }
        }
    }
}
