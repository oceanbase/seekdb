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

use std::num::NonZeroU64;
use storage_row::TabletId;
use super::Ddl;

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> error::Result<Option<storage_row::IndexRow>> + 'a;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn backfill_projected(
        &self, catalog: &catalog::CatalogEdit<'_>, target: impl catalog_storage::NewIndex,
        table: &catalog::Table, unique: bool, brin_tablet: Option<TabletId>,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<storage_row::IndexRow>>,
    ) -> error::Result<()> {
        let mut ranges = row_store::brin::Summaries::default();
        self.backfill_index(target, table.tablet, table.revision, unique, unique.then_some(table),
            &mut |primary, row| {
                let entry = project(primary, row)?;
                if brin_tablet.is_none() { return Ok(entry); }
                if let Some(entry) = entry { ranges.add(primary, &entry.key)?; }
                Ok(None)
            })?;
        if let Some(tablet) = brin_tablet { catalog.store_brin_ranges(tablet, ranges)?; }
        Ok(())
    }

    pub(super) fn backfill_index(
        &self,
        target: impl catalog_storage::NewIndex,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        conflict_table: Option<&catalog::Table>,
        project: &mut IndexKey<'_>,
    ) -> error::Result<()> {
        target.backfill(table, revision, unique, project, |tablet, primary, row, error| {
            let Some(table) = conflict_table else { return Err(error) };
            let descriptor = table.clone().into_descriptor()?;
            let values = descriptor.codec().decode(primary, row, None)?;
            Err(descriptor.index_build_error(
                row_store::Error::DuplicateKey { tablet }, values.values(),
            ))
        })
    }
}
