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

use crate::{Ddl, DropBehavior};
use catalog::{CatalogEdit, TableName};
use catalog_types::native_table::VersionedColumns;

/// A type command still checks dependent objects when the new declaration
/// equals the old one. The final descriptor alone loses that information.
#[derive(Default)]
pub(super) struct CompositeChanges {
    pub dropped: Vec<(usize, DropBehavior)>,
    pub retyped: std::collections::BTreeSet<u64>,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn create_composite(
        &self,
        name: TableName<'_>,
        schema: &catalog_types::native_table::VersionedColumns,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_composite(name, schema)?))
    }

    pub(super) fn alter_composite(
        &self,
        name: TableName<'_>,
        path: catalog::SearchPath<'_>,
        modify: impl FnOnce(&mut VersionedColumns) -> error::Result<CompositeChanges>,
        mut rebind: impl FnMut(&sql_types::SqlType, &str) -> error::Result<query::Expr>,
    ) -> error::Result<Vec<String>> {
        self.execute(|catalog| {
            let (oid, mut schema) = catalog.lock_composite_schema(name)?;
            let CompositeChanges { dropped, retyped } = modify(&mut schema)?;
            let fields = schema.columns.iter().enumerate()
                .filter(|(_, c)| retyped.contains(&c.definition.storage.id))
                .map(|(index, _)| (index + 1) as i64);
            let checks = catalog.domain_checks_for_fields(oid, fields)?;
            let mut targets = Vec::with_capacity(dropped.len());
            for (slot, behavior) in dropped {
                targets.push((catalog::ObjectAddress::column(oid, i64::try_from(slot + 1)?)?, behavior));
            }
            let mut notices = Vec::new();
            if !targets.is_empty() {
                let plan = catalog.plan_deletions(targets.iter().copied())?;
                let roots = targets.iter().map(|(addr, _)| *addr).collect::<Vec<_>>();
                notices = plan.cascade_notices(&roots, path)?;
                self.apply_deletions(&catalog, plan, &mut [])?;
            }
            // Dropped constraints must no longer be compiled when the
            // descriptors for old row projection are opened.
            let indexes = self.with_catalog(|catalog| {
                let change = catalog.revise_composite(oid, schema, &retyped)?;
                self.project_records(&catalog, change)
            })?;
            for (stored, ty) in checks {
                let expression = rebind(&ty, &stored.sql)?;
                self.with_catalog(|catalog| Ok(catalog.replace_domain_check(stored, expression)?))?;
            }
            self.rebuild_record_indexes(indexes)?;
            Ok(notices)
        })
    }

    pub(crate) fn project_records(
        &self,
        catalog: &CatalogEdit<'_>,
        change: Option<catalog::RecordChange>,
    ) -> error::Result<catalog::RecordIndexes> {
        let Some(change) = change else { return Ok(Default::default()) };
        let width = change.width;
        let projection = &change.projection;
        for (mut edit, source, paths) in change.tables {
            // Dropping a field can coalesce formerly distinct primary or
            // secondary keys. Build fresh roots under the destination codec
            // and use the same uniqueness checks as ALTER COLUMN TYPE.
            let mut transforms = std::collections::BTreeMap::new();
            for (slot, column) in source.codec().columns().iter().enumerate() {
                let Some(nested) = paths.get(&column.column_type.sql_type.oid()) else { continue };
                let transform: row_store::RowTransform<'_> = Box::new(move |row| {
                    let mut value = row[slot].clone();
                    if !value.is_null() {
                        for path in nested {
                            let bytes = value.as_bytes().map_err(|_| row_store::Error::InvalidRow)?
                                .ok_or(row_store::Error::InvalidRow)?;
                            let bytes = values::record::project_nested(bytes, path, width, projection)
                                .map_err(row_store::Error::from)?;
                            value = values::ScalarValue::binary(bytes.into());
                        }
                    }
                    Ok(value)
                });
                transforms.insert(column.id, transform);
            }
            if transforms.is_empty() {
                return Err(catalog::Error::InvalidCatalog.into());
            }
            let schema = edit.table().schema().clone();
            let action = crate::table::layout::StorageAction::Rewrite;
            let retired = self.stage_altered_layout(catalog, &mut edit, &schema, action)?;
            let target = edit.table().clone().into_descriptor()?.in_schema(&edit.namespace);
            catalog.stage_table(edit, catalog::TableChange::Storage)?;
            let preserve_locator = !target.is_temporary();
            self.copy_rows(
                crate::rewrite::RowWork {
                    source,
                    target,
                    schema,
                    action,
                    retired,
                    transforms,
                    checks: Vec::new(),
                    generated: Vec::new(),
                    identities: Vec::new(),
                },
                preserve_locator,
                None,
            )?;
        }
        Ok(change.indexes)
    }
}
