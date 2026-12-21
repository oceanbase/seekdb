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

use std::ops::Bound;

use transaction::{FrozenTabletData, ScanRange, Snapshot, TabletId, TabletPublication};

use super::{Error, PhysicalRow, TabletRestorePoint, TabletStore, sequence};

impl TabletStore {
    /// Copy one committed source view into a new, independently writable root.
    /// The catalog must publish the destination only after this returns.
    pub fn fork_tablet(
        &self,
        source: TabletId,
        target: TabletId,
        snapshot: &Snapshot,
        replay_lsn: u64,
    ) -> Result<(), Error> {
        let version = snapshot.version();
        if source == target || target.0 == 0 || version == 0 || replay_lsn == 0 {
            return Err(Error::InvalidExport);
        }
        match self.pin(target) {
            Ok(root) if root.flushed_through() >= version && root.history_floor >= version => {
                // Replay can encounter the durable copy before its catalog entry.
                return Ok(());
            }
            Ok(_) => return Err(Error::StaleRoot),
            Err(Error::UnregisteredTablet(_)) => {}
            Err(error) => return Err(error),
        }

        let committed = snapshot.committed_at(version).map_err(Error::transaction)?;
        let (read, metadata) = self.pin_read_with(&committed, || {
            let pinned = self.pin(source)?;
            Ok((pinned.view, pinned.snapshot))
        })?;
        let sequence = match sequence::Counter::read(&metadata, source)? {
            sequence::Counter::RowIds(base) => {
                sequence::Counter::RowIds(self.row_id_bound(&committed, source, base)?)
            }
            position => position,
        };
        let rows = read.scan(ScanRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?.map(|result| {
            let (key, row) = result?;
            Ok(PhysicalRow { key, version, data: FrozenTabletData::Value(row.value) })
        });
        let point = TabletRestorePoint {
            tablet: target,
            coverage: Some(TabletPublication { tablet: target, from_exclusive: 0, through: version, replay_lsn }),
            history_floor: version,
            backfill: None,
            attempt: None,
        };
        self.restore_tablet_image(point, sequence, None, &[], rows)
    }
}
