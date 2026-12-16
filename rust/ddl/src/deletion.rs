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

//! DDL owns locking and physical retirement. The catalog computes the
//! dependency closure and removes the typed records on the same snapshot.
use super::{Ddl, DropBehavior};
use catalog::{CatalogEdit, ObjectAddress, TableEdit, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn delete_with_notices(
        &self,
        catalog: &CatalogEdit<'_>,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
        locked: &mut [TableEdit],
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        if roots.is_empty() { return Ok(Vec::new()); }
        let plan = match catalog.dependency_closure(roots, behavior) {
            Err(catalog::Error::DependentObjects) => {
                let error = match catalog.describe_blockers(roots, path)? {
                    Some((name, blockers)) => catalog::Error::ObjectInUse(name, blockers),
                    None => catalog::Error::DependentObjects,
                };
                return Err(error.into());
            }
            result => result?,
        };
        let notices = if behavior == DropBehavior::Cascade {
            plan.cascade_notices(roots, path)?
        } else {
            Vec::new()
        };
        self.apply_deletions(catalog, plan, locked)?;
        Ok(notices)
    }

    pub(super) fn delete_objects(
        &self,
        catalog: &CatalogEdit<'_>,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
        locked: &mut [TableEdit],
    ) -> error::Result<()> {
        if roots.is_empty() {
            return Ok(());
        }
        let plan = catalog.dependency_closure(roots, behavior)?;
        self.apply_deletions(catalog, plan, locked)
    }

    pub(super) fn apply_deletions(
        &self,
        catalog: &CatalogEdit<'_>,
        plan: catalog::DependencyClosure<'_>,
        locked: &mut [TableEdit],
    ) -> error::Result<()> {
        let mut retired = Vec::new();
        let additional = plan.additional_tables(locked, &mut retired)?;
        for (mut edit, change) in plan.table_revisions(catalog, locked)? {
            retired.extend(plan.detach_indexes(&mut edit));
            let table = edit.table();
            self.storage
                .stage_revision(table.tablet, table.revision)?;
            if matches!(change, catalog::TableChange::Columns { .. }) {
                self.project_records(
                    catalog,
                    catalog.table_record_change(edit.columns(), table.schema(), |_| false)?,
                )?;
                self.stage_layout(table.tablet, table.schema())?;
            }
            catalog.stage_table(edit, change)?;
        }
        for edit in locked.iter_mut() {
            if plan.drops_table(edit) {
                retired.extend(edit.table().tablets());
            } else {
                retired.extend(plan.detach_indexes(edit));
            }
        }
        // A schema cascade discovers its members through the graph. Root
        // tables and owners of explicitly selected indexes are already locked.
        for (schema, table, oid) in additional {
            let edit = catalog.table(TableName {
                schema: &schema,
                table: &table,
            })?;
            if edit.table().oid != oid {
                return Err(error::transaction::Failure::StaleSchema.into());
            }
            retired.extend(edit.table().tablets());
        }
        self.retire(&retired)?;
        plan.apply()?;
        Ok(())
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn drop_relations(
        &self,
        mut names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: DropBehavior,
        path: catalog::SearchPath<'_>,
        lock: impl Fn(&CatalogEdit<'_>, TableName<'_>) -> Result<ObjectAddress, catalog::Error>,
    ) -> error::Result<Vec<String>> {
        names.sort_unstable_by_key(|n| (n.schema, n.table));
        names.dedup_by_key(|n| (n.schema, n.table));
        self.execute(|catalog| {
            let mut roots = Vec::new();
            for name in names {
                match lock(&catalog, name) {
                    Err(catalog::Error::TableNotFound | catalog::Error::SchemaNotFound)
                        if if_exists =>
                    {
                        continue
                    }
                    root => roots.push(root?),
                }
            }
            self.delete_with_notices(&catalog, &roots, behavior, &mut [], path)
        })
    }
}
