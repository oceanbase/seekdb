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

//! Validate all rows affected by a tighter DEFAULT bound before publication.
use super::Ddl;
use catalog::{
    partition::{Bound, Strategy},
    TableName,
};
use catalog_types::native_table::VersionedColumns;

pub struct PartitionKey<'a> {
    pub strategy: Strategy,
    pub bind: Box<dyn FnOnce(&catalog_types::Table) -> error::Result<Vec<catalog::partition::Key>> + 'a>,
}

#[derive(Default)]
pub struct PartitionOptions<'a> {
    pub generated: Vec<super::GeneratedColumn<'a>>,
    pub partition: Option<PartitionKey<'a>>,
    pub not_null: Vec<catalog_types::change::NotNullName>,
    pub indexes: Vec<catalog_types::change::InlineIndex>,
    pub checks: Vec<super::CheckChange<'a>>,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn create_partition<'a>(
        &self,
        name: TableName<'_>,
        parent: TableName<'_>,
        unlogged: bool,
        options: &[catalog::RelationOption<'_>],
        bind: impl FnOnce(&catalog::partition::PartitionMap) -> error::Result<Bound>,
        configure: impl FnOnce(&mut VersionedColumns, &VersionedColumns) -> error::Result<PartitionOptions<'a>>,
    ) -> error::Result<Vec<String>> {
        self.execute(|catalog| {
            let edit = catalog.lock_parent(parent)?;
            self.check_inactive(edit.columns().oid(), parent.table, "CREATE TABLE .. PARTITION OF")?;
            catalog.require_vacant_table(name)?;
            edit.validate_child_namespace(name.schema)?;
            let bound = bind(&edit.map)?;
            edit.map.validate(&bound)?;
            self.validate_default(&catalog, &edit, &bound)?;
            let mut schema = edit.new_leaf_schema()?;
            let PartitionOptions {
                generated,
                not_null,
                mut indexes,
                mut checks,
                partition,
            } = configure(&mut schema, &edit.schema)?;
            if indexes.iter().any(|key| key.primary) {
                catalog.check_partition_primary(&edit, name.table)?;
            }
            let primary = if partition.is_none() {
                if let Some(key) = catalog.leaf_primary(&edit)? {
                    indexes.push(key);
                }
                catalog::take_clustered_primary(&mut schema, &mut indexes)?
            } else {
                None
            };
            let primary_name = primary.as_ref().filter(|key| !key.generated)
                .map(|key| std::str::from_utf8(&key.name)).transpose()?;
            checks.extend(
                catalog.parent_checks(&edit)?.into_iter()
                    .map(|check| super::CheckChange::Inherit(check.into())),
            );
            let create = super::CreateTable {
                foreign_server: None,
                name,
                definition: catalog::TableDefinition {
                    unlogged,
                    options,
                    not_null: &not_null,
                    indexes: &indexes,
                    primary_name,
                    primary_include: primary.as_ref().map_or(&[], |key| &key.include),
                    ..(&schema).into()
                },
                partition,
                expressions: super::TableExpressions { checks, generated },
            };
            let merged = self.stage_new_table(catalog, create, Some((&edit, &bound)))?;
            self.inherit_indexes(name)?;
            self.with_catalog(|catalog| Ok(catalog.inherit_triggers(edit.columns().oid(), name)?))?;
            Ok(merged)
        })
    }

    fn validate_default(
        &self,
        catalog: &catalog::CatalogEdit<'_>,
        edit: &catalog::PartitionEdit,
        bound: &Bound,
    ) -> error::Result<()> {
        for default in catalog.lock_default(edit)? {
            self.validate_rows(catalog, edit, bound, default.table(), false)?;
        }
        Ok(())
    }

    fn validate_rows(
        &self,
        catalog: &catalog::CatalogEdit<'_>,
        edit: &catalog::PartitionEdit,
        bound: &Bound,
        leaf: &catalog::Table,
        expected: bool,
    ) -> error::Result<()> {
        let read = self.storage.read(leaf.tablet)?;
        let map = edit.validation_map(leaf)?;
        let table = leaf.clone().into_descriptor()?;
        let ancestors = if expected {
            catalog.ancestor_maps(edit, table.codec())?
        } else {
            Vec::new()
        };
        let mut rows = row_store::scan(table.codec(), &read, None, None)?;
        while let Some(row) = rows.advance()? {
            for (id, ancestor) in &ancestors {
                match ancestor.route(row.values()) {
                    Ok(route) if route == *id => {}
                    Err(error) if !matches!(error.downcast_ref(), Some(catalog::Error::PartitionViolation)) => return Err(error),
                    _ => {
                        return Err(catalog::Error::InvalidPartitionData(leaf.oid).into());
                    }
                }
            }
            if map.accepts(bound, row.values())? != expected {
                return Err(if expected {
                    catalog::Error::InvalidPartitionData(leaf.oid)
                } else {
                    catalog::Error::DefaultPartitionViolation(leaf.oid)
                }
                .into());
            }
        }
        Ok(())
    }

    pub fn begin_detach(
        &self, parent: TableName<'_>, child: TableName<'_>,
    ) -> error::Result<(catalog::Oid, catalog::Oid)> {
        self.execute(|catalog| Ok(catalog.begin_detach(parent, child)?))
    }

    pub fn finish_detach(&self, parent: catalog::Oid, child: catalog::Oid) -> error::Result<()> {
        self.execute(|catalog| {
            for leaf in catalog.finish_detach(parent, child)?.tables {
                let table = leaf.table();
                self.storage.stage_revision(table.tablet, table.revision)?;
            }
            Ok(())
        })
    }

    pub fn alter_partition(
        &self,
        parent: TableName<'_>,
        child: TableName<'_>,
        bind: impl FnOnce(&catalog::partition::PartitionMap) -> error::Result<Option<Bound>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let edit = catalog.lock_parent(parent)?;
            let bound = bind(&edit.map)?;
            self.check_inactive(edit.columns().oid(), parent.table, "ALTER TABLE")?;
            let keys = catalog.membership_foreign_keys(edit.columns().oid(), bound.is_some())?;
            let mut tree = catalog.lock_membership_target(child)?;
            if bound.is_none() && !keys.is_empty() {
                let id = tree.parents.first().map(|p| p.columns().oid())
                    .or_else(|| tree.tables.first().map(|t| t.columns().oid()))
                    .ok_or(catalog::Error::InvalidCatalog)?;
                for key in &keys {
                    self.check_detach(key, id)?;
                }
            }
            catalog.stage_membership(&edit, &mut tree, bound.as_ref(), false)?;
            if let Some(bound) = &bound {
                self.validate_default(&catalog, &edit, bound)?;
            }
            for leaf in tree.tables {
                let table = leaf.table();
                if let Some(bound) = &bound {
                    self.validate_rows(&catalog, &edit, bound, table, true)?;
                }
                self.storage
                    .stage_revision(table.tablet, table.revision)?;
            }
            if bound.is_some() {
                // Membership validation checks that the columns are already
                // NOT NULL. Promote a missing key through the same atomic
                // rewrite as ALTER ADD PRIMARY KEY before linking the indexes.
                if let Some(mut key) = catalog.leaf_primary(&edit)? {
                    let version = self.with_catalog(|catalog| {
                        let tree = catalog.lock_membership_target(child)?;
                        let target = tree.parents.first().map(|p| p.columns())
                            .or_else(|| tree.tables.first().map(|t| t.columns()))
                            .ok_or(catalog::Error::InvalidCatalog)?;
                        if target.schema().primary_key().is_some() || catalog.primary_columns(target)?.is_some() {
                            return Ok(None);
                        }
                        Ok(Some(target.version()?))
                    })?;
                    if let Some(version) = version {
                        key.name = format!("{}_pkey", child.table).into_bytes();
                        self.alter_table(child, version, super::AlterMode::Definition, |locked, plan| {
                            if locked.target.oid() == version.oid {
                                plan.add_index(key.clone(), false);
                            }
                            Ok(())
                        })?;
                    }
                }
                self.inherit_indexes(child)?;
                self.with_catalog(|catalog| Ok(catalog.inherit_triggers(edit.columns().oid(), child)?))?;
                for key in keys {
                    self.validate_foreign_key(key)?;
                }
            }
            Ok(())
        })
    }
}
