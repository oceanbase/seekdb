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

use super::Ddl;
use catalog::{ConstraintTarget, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<S> {
    pub fn drop_constraint(
        &self,
        name: TableName<'_>,
        constraint: &[u8],
        behavior: super::DropBehavior,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let mut edit = catalog.table(name)?;
            match catalog.constraint_target(&edit, constraint)? {
                ConstraintTarget::NotNull(column) => {
                    let mut schema = edit.table().schema().clone();
                    schema.generation = schema
                        .generation
                        .checked_add(1)
                        .ok_or(catalog::Error::IdExhausted)?;
                    let slot = schema
                        .columns
                        .iter_mut()
                        .find(|c| c.definition.storage.id == column)
                        .ok_or(catalog::Error::InvalidCatalog)?;
                    slot.definition.nullable = true;
                    self.apply_revision(catalog, edit, &schema, Some(behavior), &[])
                }
                ConstraintTarget::Primary(address) => {
                    self.delete_objects(
                        &catalog,
                        &[address],
                        behavior,
                        std::slice::from_mut(&mut edit),
                    )?;
                    let mut schema = edit.table().schema().clone();
                    schema.generation = schema
                        .generation
                        .checked_add(1)
                        .ok_or(catalog::Error::IdExhausted)?;
                    schema
                        .use_row_id()
                        .map_err(|_| catalog::Error::InvalidCatalog)?;
                    self.rewrite(catalog, edit, &schema, None)
                }
                ConstraintTarget::Unique(address) => {
                    self.remove_indexes(catalog, vec![edit], &[address], behavior)
                }
            }
        })
    }
}
