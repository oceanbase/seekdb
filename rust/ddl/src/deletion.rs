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

impl Ddl<'_> {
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
        let additional = plan.additional_tables(locked)?;
        let mut retired = Vec::new();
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
                return Err(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleSchema,
                )
                .into());
            }
            retired.extend(edit.table().tablets());
        }
        self.retire(&retired)?;
        plan.apply()?;
        Ok(())
    }
}
