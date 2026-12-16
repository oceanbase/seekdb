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

//! Metadata-only changes keep the physical column generation intact.
//! A parent and its partitions can use different attribute numbers.
use super::*;
use catalog_types::column_history::ColumnDefinition;
use catalog_storage::ObjectLockMode;

pub enum AttributeOperation {
    Default,
    Rename { only: bool },
}

pub struct AttributeEdit {
    owner: Class,
    attribute: Attribute,
}

impl CatalogEdit<'_> {
    pub fn lock_attributes(
        &self,
        table: TableName<'_>,
        expected: RelationVersion,
        name: &str,
        operation: AttributeOperation,
    ) -> Result<Vec<AttributeEdit>, Error> {
        let mode = ObjectLockMode::AccessExclusive;
        let rename = matches!(operation, AttributeOperation::Rename { .. });
        let root = if rename {
            self.lock_alteration_root(table, expected, mode)?
        } else {
            self.lock_expected_relation(table, expected, mode, &["r", "p", "v"])?
        };
        if root.oid < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        if rename && root.relispartition != 0 {
            return Err(Error::RenameInheritedColumn(name.into()));
        }
        let read = self.writer().read;
        let owners = self.lock_hierarchy(root, mode)?;
        if owners.len() > 1 && matches!(operation, AttributeOperation::Rename { only: true }) {
            return Err(Error::RenameColumnOnly(name.into()));
        }
        let affected = owners.iter().map(|c| c.oid).collect();
        owners
            .into_iter()
            .map(|owner| {
                let attribute = read
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(owner.oid, name))?
                    .filter(|a| a.attisdropped == 0 && a.attnum > 0)
                    .ok_or_else(|| if rename {
                        Error::UndefinedColumn(name.into())
                    } else {
                        Error::UnknownAttribute(name.into(), owner.relname.clone())
                    })?;
                if rename && attribute.attinhcount > 0 && owner.relispartition == 0 {
                    self.check_column_parents(owner.oid, name, &affected).map_err(|err| match err {
                        Error::InheritedColumn(column) => Error::RenameInheritedColumn(column),
                        other => other,
                    })?;
                }
                Ok(AttributeEdit { owner, attribute })
            })
            .collect()
    }

    pub fn stage_column_rename(&self, edit: &AttributeEdit, to: &str) -> Result<(), Error> {
        let w = self.writer();
        let old = &edit.attribute;
        if w.read
            .lookup::<Attribute>(Oid(2658), &relation_name_key(old.attrelid, to))?
            .is_some()
        {
            return Err(Error::DuplicateColumn);
        }
        let mut next = old.clone();
        next.attname = to.into();
        w.change(Some(old), Some(&next))?;
        // Keep the catalog's physical index descriptors in sync. Expression
        // keys (attnum 0) reference stable column IDs, never column names.
        if edit.owner.relhasindex != 0 {
            for index in w.read.children::<IndexEntry>(Oid(2678), old.attrelid)? {
                for (i, key) in index.indkey.split_ascii_whitespace().enumerate() {
                    if key.parse::<i64>().map_err(|_| Error::InvalidCatalog)? != old.attnum {
                        continue;
                    }
                    let key = (i64::from(index.indexrelid) << 16) | i64::try_from(i + 1)?;
                    let attr = w.read.require::<Attribute>(key)?;
                    let mut new = attr.clone();
                    new.attname = to.into();
                    w.change(Some(&attr), Some(&new))?;
                }
            }
        }
        Ok(())
    }

    pub fn default_column(&self, edit: &AttributeEdit) -> Result<ColumnDefinition, Error> {
        if edit.owner.relkind == "v" {
            // A view attribute records its SQL type but has no on-disk codec.
            let attr = &edit.attribute;
            let ty = attr.type_ref(self.writer().read)?;
            let (kind, size) = catalog_types::column_history::ColumnKind::from_type(ty)
                .ok_or(Error::UnsupportedView)?;
            let mut def = ColumnDefinition::for_create(
                attr._id, attr.attname.as_bytes().to_vec(), kind, size, 0, true,
            );
            def.logical_type = Some(ty);
            return Ok(def);
        }
        Ok(edit.attribute.column(self.writer().read)?.definition)
    }

    pub fn stage_column_default(
        &self,
        edit: &AttributeEdit,
        column: &ColumnDefinition,
    ) -> Result<(), Error> {
        let w = self.writer();
        let old = &edit.attribute;
        let mut new = old.clone();
        new.atthasdef = column.storage.has_current_default.into();
        if old.atthasdef != new.atthasdef {
            if new.atthasdef == 0 {
                let row = w
                    .read
                    .lookup::<DefaultExpr>(Oid(2656), &pair(old.attrelid, old.attnum))?
                    .ok_or(Error::InvalidCatalog)?;
                self.dependency_closure(
                    &[ObjectAddress::default_expr(row.oid)],
                    DropBehavior::Restrict,
                )?
                .apply()?;
            }
            w.change(Some(old), Some(&new))?;
        }
        self.write_default(&new, Some(old), column)
    }

    pub fn publish_attribute(
        &self,
        edit: AttributeEdit,
    ) -> Result<Option<(TabletId, std::num::NonZeroU64)>, Error> {
        let class = edit.owner;
        if matches!(class.relkind.as_str(), "p" | "v") {
            let mut next = class.clone();
            next._revision = next._revision.checked_add(1).ok_or(Error::IdExhausted)?;
            self.writer().change(Some(&class), Some(&next))?;
            Ok(None)
        } else {
            self.publish_table_revision(&class, &class.relpersistence)
                .map(Some)
        }
    }
}
