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

pub(super) fn index_build_error(table: &catalog::Relation, error: row_store::Error, row: &[values::ScalarValue]) -> error::Error {
    let row_store::Error::DuplicateKey { tablet } = error else { return error.into() };
    let Some((name, slots)) = table.unique_key(tablet) else { return error.into() };
    let key = slots.map(|slots| slots.into_iter().map(|i| {
        let col = &table.codec().columns()[i];
        (String::from_utf8_lossy(&col.name).into_owned(),
            col.column_type.sql_type.builtin(), row[i].clone())
    }).collect());
    if table.index_for_tablet(tablet).is_some_and(|index| index.exclusion) {
        catalog::Error::ExclusionBuildConflict { name, key }.into()
    } else {
        catalog::Error::IndexBuildConflict { name, key }.into()
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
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
            Err(index_build_error(&descriptor,
                row_store::Error::DuplicateKey { tablet }, values.values(),
            ))
        })
    }
}
