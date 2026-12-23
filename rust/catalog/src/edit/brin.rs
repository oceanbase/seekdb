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

use super::*;
use catalog_storage::ObjectLockMode;
use row_store::brin::{PAGES_PER_RANGE, Summaries, range_id};
use storage_row::Mutation;

impl CatalogEdit<'_> {
    pub fn store_brin_ranges(&self, tablet: TabletId, summaries: Summaries) -> Result<(), Error> {
        for (key, bounds) in summaries.entries() {
            self.tx.change(tablet, Mutation::put(&key, &bounds))?;
        }
        Ok(())
    }

    pub fn brin_range(&self, oid: Oid, block: u32, summarize: bool) -> Result<bool, Error> {
        let read = self.writer().read;
        let index = read.require::<Class>(oid)?;
        if index.relkind != "i" || index.relam != crate::IndexAccess::Brin.oid() {
            return Err(Error::WrongObjectType);
        }
        self.require_owner(&index)?;
        let entry = read.require::<IndexEntry>(oid)?;
        let base = read.require::<Class>(entry.indrelid)?;
        let base = self.lock_relation_path(base, ObjectLockMode::Share)?;
        let index = self.lock_resolved(index, ObjectLockMode::ShareUpdateExclusive, None)?;
        let snapshot = self.tx.view()?;
        let read = self.catalog.local(snapshot.as_ref());
        let tablet = index.root(read.db)?;
        let range = u64::from(block) / PAGES_PER_RANGE;
        let key = range.to_be_bytes();
        let exists = snapshot.get(tablet, &key)?.is_some();
        if !summarize {
            if exists {
                self.tx.change(tablet, Mutation::delete_storage_key(&key))?;
            }
            return Ok(exists);
        }
        if exists {
            return Ok(false);
        }
        let table = read.open(&base)?.into_descriptor()?;
        let target = table.index_target(oid)?;
        let mut summaries = Summaries::default();
        let mut found = false;
        let records = Records {
            tablet: table.leaf()?.base.tablet,
            snapshot: snapshot.as_ref(),
        };
        records.range(&[], None, |primary, row| -> Result<(), Error> {
            if range_id(primary).map_err(|_| Error::InvalidCatalog)? == range {
                for entry in target
                    .backfill(table.codec(), primary, row)
                    .map_err(error::Error::from)?
                {
                    summaries
                        .add(primary, &entry.key)
                        .map_err(error::Error::from)?;
                    found = true;
                }
            }
            Ok(())
        })?;
        self.store_brin_ranges(tablet, summaries)?;
        Ok(found)
    }
}
