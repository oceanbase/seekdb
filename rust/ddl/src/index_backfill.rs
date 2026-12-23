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

use catalog_storage::IndexSource;
use super::Ddl;

pub(super) struct GistBuild {
    pub ops: sql_types::postgres::ExclusionOps,
    pub name: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<String>,
}

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows> + 'a;

pub(super) fn index_build_error(table: &catalog::Relation, error: row_store::Error, row: &[values::ScalarValue]) -> error::Error {
    let row_store::Error::DuplicateKey { tablet } = error else { return error.into() };
    let Some((name, slots)) = table.unique_key(tablet) else { return error.into() };
    let key = slots.map(|slots| slots.into_iter().map(|i| {
        let col = &table.codec().columns()[i];
        (String::from_utf8_lossy(&col.name).into_owned(),
            col.column_type.sql_type.builtin(), row[i].clone())
    }).collect());
    if table.index_for_tablet(tablet).is_some_and(|index| index.exclusion) {
        catalog::Error::ExclusionBuildConflict {
            name, schema: table.schema_name.to_string(), table: table.name.clone(), key,
        }.into()
    } else {
        catalog::Error::IndexBuildConflict {
            name, schema: table.schema_name.to_string(), table: table.name.clone(), key,
        }.into()
    }
}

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
        source: IndexSource,
        unique: bool,
        conflict_table: Option<&catalog::Table>,
        exclusion: Option<GistBuild>,
        project: &mut IndexKey<'_>,
    ) -> error::Result<()> {
        // The table is locked against writes during exclusion builds. Keys
        // can conflict even when their byte encodings are distinct.
        let mut seen = Vec::<Vec<u8>>::new();
        let mut checked = |primary: &[u8], row: &[u8]| -> error::Result<_> {
            let entries = project(primary, row)?;
            if let Some(GistBuild { ops, name, schema, table, columns }) = &exclusion {
                for entry in &entries {
                    for other in &seen {
                        if ops.conflicts(&entry.key, other).ok_or(catalog::Error::InvalidCatalog)? {
                            return Err(catalog::Error::GistBuildConflict {
                                name: name.clone(), schema: schema.clone(), table: table.clone(),
                                columns: columns.clone(),
                                first: ops.decode(other).ok_or(catalog::Error::InvalidCatalog)?,
                                second: ops.decode(&entry.key).ok_or(catalog::Error::InvalidCatalog)?,
                            }.into());
                        }
                    }
                    seen.push(entry.key.clone());
                }
            }
            Ok(entries)
        };
        target.backfill(source, unique, &mut checked, |tablet, primary, row, error| {
            let Some(table) = conflict_table else { return Err(error) };
            let descriptor = table.clone().into_descriptor()?;
            let values = descriptor.codec().decode(primary, row, None)?;
            Err(index_build_error(&descriptor,
                row_store::Error::DuplicateKey { tablet }, values.values(),
            ))
        })
    }
}
