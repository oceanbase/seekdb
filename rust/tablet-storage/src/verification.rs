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
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroUsize,
    time::Instant,
};

use transaction::{TabletId, visit_column_row};

use crate::{Error, TabletRoot, TabletStore, committed_scan::CommittedScan, history, prefix};

pub struct IndexColumn {
    pub id: u32,
    pub default: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowDigest {
    pub rows: u64,
    pub hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexCheck {
    pub data: RowDigest,
    pub index: RowDigest,
}

pub struct IndexVerification {
    snapshot: kv::Snapshot,
    tablets: [Vec<TabletId>; 2],
    columns: Vec<IndexColumn>,
    version: u64,
    digests: [RowDigest; 2],
    side: usize,
    tablet: usize,
    scan: CommittedScan,
}

impl TabletStore {
    /// Start comparing visible row projections in one immutable storage view.
    pub fn start_index_verification(
        &self,
        data_tablets: Vec<TabletId>,
        index_tablets: Vec<TabletId>,
        columns: Vec<IndexColumn>,
        version: u64,
    ) -> Result<IndexVerification, Error> {
        if data_tablets.is_empty() || index_tablets.is_empty() || version == 0
            || columns.first().is_some_and(|column| column.id == 0)
            || columns.windows(2).any(|pair| pair[0].id >= pair[1].id)
        {
            return Err(Error::InvalidExport);
        }
        let snapshot = self.store.snapshot()?;
        for &tablet in data_tablets.iter().chain(&index_tablets) {
            let root = snapshot.get(&prefix(0, tablet))?.ok_or(Error::UnregisteredTablet(tablet))?;
            let root = TabletRoot::decode(tablet, &root)?;
            if root.coverage.is_none_or(|root| root.through < version) {
                return Err(Error::CutoffPending);
            }
            if history::read_floor(&snapshot, tablet)? > version {
                return Err(Error::Transaction(transaction::Error::SnapshotExpired));
            }
        }
        Ok(IndexVerification {
            snapshot,
            tablets: [data_tablets, index_tablets],
            columns,
            version,
            digests: [RowDigest::default(); 2],
            side: 0,
            tablet: 0,
            scan: CommittedScan::default(),
        })
    }
}

impl IndexVerification {
    /// Count every visited physical key against the work budget, including
    /// obsolete versions. A yield keeps the original view and both digests.
    pub fn advance(
        &mut self,
        budget: NonZeroUsize,
        deadline: Instant,
    ) -> Result<Option<IndexCheck>, Error> {
        let mut remaining = budget.get();
        while self.side < self.tablets.len() {
            if remaining == 0 || Instant::now() >= deadline {
                return Ok(None);
            }
            let tablet = self.tablets[self.side][self.tablet];
            let digest = &mut self.digests[self.side];
            if self.scan.visit(&self.snapshot, tablet, self.version, &mut remaining, deadline, |row| {
                digest.hash = digest.hash.wrapping_add(hash_row(row, &self.columns)?);
                digest.rows = digest.rows.checked_add(1).ok_or(Error::Corrupt)?;
                Ok(())
            })? {
                self.next_tablet();
            }
        }
        Ok(Some(IndexCheck { data: self.digests[0], index: self.digests[1] }))
    }

    fn next_tablet(&mut self) {
        self.scan = CommittedScan::default();
        self.tablet += 1;
        if self.tablet == self.tablets[self.side].len() {
            self.tablet = 0;
            self.side += 1;
        }
    }
}

fn hash_row(row: &[u8], columns: &[IndexColumn]) -> Result<u64, Error> {
    let mut hash = DefaultHasher::new();
    let mut projection = columns.iter().peekable();
    visit_column_row(row, |id, bytes| {
        while let Some(column) = projection.next_if(|column| column.id < id) {
            column.default.as_deref().hash(&mut hash);
        }
        if projection.next_if(|column| column.id == id).is_some() {
            bytes.hash(&mut hash);
        }
    }).map_err(|_| Error::Corrupt)?;
    for column in projection {
        column.default.as_deref().hash(&mut hash);
    }
    Ok(hash.finish())
}
