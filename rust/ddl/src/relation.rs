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

use storage_row::RowRead;
use super::Ddl;
use catalog::{TableChange, TableName};

/// The relation's own definition. Partition membership is supplied only
/// after its owner has been locked and the bound has been validated.
pub struct CreateTable<'a> {
    pub foreign_server: Option<&'a str>,
    pub name: TableName<'a>,
    pub definition: catalog::TableDefinition<'a>,
    pub partition: Option<super::PartitionKey<'a>>,
    pub expressions: super::TableExpressions<'a>,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn change_relation_privileges(
        &self, mut names: Vec<TableName<'_>>, grantees: &[&str],
        rights: Option<sql_types::postgres::acl::Privileges>,
        columns: &[(&str, sql_types::postgres::acl::Privileges)], change: catalog::PrivilegeChange, explicit: bool,
    ) -> error::Result<Vec<catalog::GrantWarning>> {
        self.catalog.pin_roles(&self.storage)?;
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            let mut warnings = Vec::new();
            for name in names {
                warnings.extend(catalog.change_relation_privileges(name, grantees, rights, columns, change, explicit)?);
            }
            Ok(warnings)
        })
    }

    pub fn comment(&self, name: catalog::TableName<'_>, target: catalog::CommentTarget<'_>, text: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_comment(name, target, text)?))
    }

    pub fn create_table<'n, 'd>(
        &self,
        name: impl Into<TableName<'n>>,
        definition: impl Into<catalog::TableDefinition<'d>>,
    ) -> error::Result<()> {
        self.define_table(CreateTable {
            foreign_server: None,
            name: name.into(),
            definition: definition.into(),
            partition: None,
            expressions: Default::default(),
        })
    }

    /// Publish cardinality from the same snapshot for ANALYZE and VACUUM.
    /// Storage maintenance owns flushing and reclaiming tablet generations.
    pub fn maintain_table(
        &self,
        name: TableName<'_>,
        columns: &[&str],
        analyze_target: Option<i64>,
    ) -> error::Result<bool> {
        use std::ops::Bound::Unbounded;
        self.execute(|catalog| {
            let mut targets = catalog.lock_maintenance(name, columns, analyze_target)?;
            if targets.is_empty() { return Ok(false); }
            for i in 0..targets.len() {
                let (ancestors, rest) = targets.split_at_mut(i);
                let target = &mut rest[0];
                let Some(heap) = target.heap() else { continue };
                let read = self.storage.read(heap.tablet)?;
                if let Some(sample) = &mut target.sample {
                    let relation = sample.relation().clone();
                    let mut mappings = Vec::new();
                    let mut next = target.parent;
                    while let Some(index) = next {
                        let parent = &ancestors[index];
                        if let Some(sample) = &parent.sample {
                            mappings.push((index, sample.leaf_mapping(&relation)?));
                        }
                        next = parent.parent;
                    }
                    let mut rows = row_store::scan(relation.codec(), &read, None, None)?;
                    while let Some(row) = rows.advance()? {
                        sample.observe(row.values());
                        for (index, mapping) in &mappings {
                            if let Some(parent) = &mut ancestors[*index].sample {
                                parent.observe(&mapping.parent_values(row.values())?);
                            }
                        }
                        target.count += 1;
                    }
                } else {
                    let rows = read.scan(storage_row::ScanRange {
                        lower: Unbounded, upper: Unbounded, reverse: false, limit: usize::MAX,
                    })?;
                    for row in rows {
                        row?;
                        target.count += 1;
                    }
                }
            }
            while let Some(mut target) = targets.pop() {
                if let Some(index) = target.parent {
                    targets[index].count += target.count;
                }
                if let Some(sample) = target.sample.take() {
                    catalog.publish_statistics(&mut target, sample, self.notice)?;
                }
                catalog.publish_cardinality(target)?;
            }
            Ok(true)
        })
    }

    pub fn define_table(&self, create: CreateTable<'_>) -> error::Result<()> {
        self.execute(|catalog| {
            catalog.require_vacant_table(create.name)?;
            self.stage_new_table(catalog, create, None)?;
            Ok(())
        })
    }

    /// Install attributes first so self-references see the new row type.
    /// New relations have neither old rows to scan nor children to alter.
    pub(super) fn stage_new_table(
        &self,
        mut catalog: catalog::CatalogEdit<'_>,
        create: CreateTable<'_>,
        membership: Option<(&catalog::PartitionEdit, &catalog::partition::Bound)>,
    ) -> error::Result<Vec<String>> {
        let CreateTable { name, definition, partition, expressions, foreign_server } = create;
        catalog.reserve_constraints(
            expressions.checks.iter().filter_map(super::CheckChange::explicit_name),
        );
        let schema = definition.schema;
        let parent = partition.is_some();
        let foreign = if let Some(server) = foreign_server {
            if parent || membership.is_some() {
                return Err(catalog::Error::UnsupportedConstraint.into());
            }
            Some(catalog.stage_foreign_table(name, definition, server)?)
        } else if let Some(key) = partition {
            if definition.unlogged {
                return Err(catalog::Error::UnsupportedConstraint.into());
            }
            let mut table = catalog.stage_parent(name, schema, definition.not_null, membership)?;
            for declaration in &expressions.generated {
                let column = table.columns.iter_mut().find(|c| c.name == declaration.name)
                    .ok_or(catalog::Error::MissingColumn)?;
                column.generated = true;
            }
            let keys = (key.bind)(&table)?;
            self.create_identities(name, schema)?;
            self.with_catalog(|catalog| {
                Ok(catalog.stage_partition_key(&table, schema, key.strategy, keys)?)
            })?;
            self.populate_indexes(self.stage_partition_keys(name, definition.indexes)?)?;
            None
        } else {
            let roots = catalog.new_relations(1 + definition.indexes.len())?;
            let tablets = roots.iter().map(catalog::NewRelation::tablet).collect::<Vec<_>>();
            self.storage.stage_roots(&tablets)?;
            self.stage_layout(tablets[0], schema)?;
            if let Some((owner, bound)) = membership {
                catalog.stage_partition(owner, name, bound, definition, &roots)?;
            } else {
                catalog.stage_create_table(name, definition, &roots)?;
            }
            self.create_identities(name, schema)?;
            None
        };

        let mut merged = Vec::new();
        let inherited = membership.map(|(owner, _)| owner).filter(|owner| {
            owner.schema.columns.iter().any(|c| c.definition.generated && c.lifetime.contains(owner.schema.generation))
        });
        if !expressions.is_empty() || inherited.is_some() {
            let mut table = self.with_catalog(|catalog| {
                if let Some(table) = foreign {
                    Ok(table)
                } else if parent {
                    Ok(catalog.lock_parent(name)?.binding_relation(schema)?.in_schema(name.schema))
                } else {
                    Ok(catalog.table(name)?.binding_relation()?)
                }
            })?;
            if let Some(owner) = inherited {
                let overrides = expressions.generated.iter().map(|column| column.name).collect::<Vec<_>>();
                self.with_catalog(|catalog| Ok(catalog.inherit_generated(owner, &table, &overrides)?))?;
            }
            self.stage_generated(&table, expressions.generated)?;
            if !expressions.checks.is_empty() {
                self.prepare_virtuals(&mut table)?;
                self.stage_checks(&table, expressions.checks, false, &mut Vec::new(), &mut merged)?;
            }
        }
        Ok(merged)
    }

    pub(super) fn create_identities(
        &self,
        name: TableName<'_>,
        schema: &catalog_types::native_table::VersionedColumns,
    ) -> error::Result<Vec<(u64, catalog::SequenceCounter)>> {
        let count = schema
            .columns
            .iter()
            .filter(|column| {
                column.lifetime.contains(schema.generation)
                    && column
                        .definition
                        .identity
                        .as_ref()
                        .is_some_and(|identity| identity.sequence == catalog::Oid::INVALID)
            })
            .count();
        if count == 0 {
            return Ok(Vec::new());
        }
        self.with_catalog(|catalog| {
            let tablets = catalog.new_tablets(count)?;
            self.storage.stage_roots(&tablets)?;
            Ok(catalog.stage_identity_sequences(name, schema, &tablets)?)
        })
    }

    pub fn drop_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.drop_tables(vec![name.into()], false, catalog::DropBehavior::Restrict, catalog::SearchPath::new(&[], "")).map(drop)
    }

    pub fn drop_foreign_tables(
        &self, mut names: Vec<TableName<'_>>, behavior: catalog::DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            let roots = names.into_iter().map(|name| catalog.lock_foreign_table(name))
                .collect::<Result<Vec<_>, _>>()?;
            self.delete_with_notices(&catalog, &roots, behavior, &mut [], path)
        })
    }

    pub fn drop_tables(
        &self,
        mut names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: catalog::DropBehavior,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            let mut roots = Vec::new();
            let mut locked = Vec::new();
            for name in names {
                if let Some(root) = catalog.lock_partition_tree(name)? {
                    self.check_relation_use(root, name.table, "DROP TABLE")?;
                    roots.push(catalog::ObjectAddress::relation(root));
                    continue;
                }
                match catalog.table(name) {
                    Err(catalog::Error::TableNotFound | catalog::Error::SchemaNotFound)
                        if if_exists =>
                    {
                        continue
                    }
                    result => {
                        let edit = result?;
                        self.check_relation_use(edit.table().oid, name.table, "DROP TABLE")?;
                        roots.push(catalog::ObjectAddress::relation(edit.table().oid));
                        locked.push(edit);
                    }
                }
            }
            self.delete_with_notices(&catalog, &roots, behavior, &mut locked, path)
        })
    }

    pub fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .stage_rename_table(from, to)
                .map_err(error::Error::from)
        })
    }

    pub fn rename_index(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, to: &str, index_syntax: bool,
    ) -> error::Result<()> {
        let mode = if index_syntax {
            catalog_storage::ObjectLockMode::ShareUpdateExclusive
        } else {
            catalog_storage::ObjectLockMode::AccessExclusive
        };
        self.execute(|catalog| Ok(catalog.rename_index(name, expected, to, mode)?))
    }

    pub fn rename_constraint(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, from: &str, to: &str, only: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_constraint(name, expected, from, to, only)?))
    }

    pub fn set_replica_identity(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, identity: catalog::ReplicaIdentity<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.set_replica_identity(name, expected, identity)?))
    }

    pub fn set_cluster_index(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, index: Option<&str>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.set_cluster_index(name, expected, index)?))
    }

    pub fn alter_attribute_settings(
        &self,
        name: TableName<'_>,
        expected: catalog::Oid,
        changes: &[catalog::AttributeChange<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_attribute_settings(name, expected, changes)?))
    }

    pub fn alter_view_options(
        &self,
        name: TableName<'_>,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_view_options(name, options)?))
    }

    pub fn alter_options(
        &self,
        name: TableName<'_>,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_options(name, options)?))
    }

    pub fn set_persistence(&self, name: TableName<'_>, unlogged: bool) -> error::Result<()> {
        self.execute(|catalog| self.apply_persistence(catalog.stage_persistence(name, unlogged, None)?))
    }

    pub fn alter_sequence(
        &self,
        name: TableName<'_>,
        changes: &catalog_types::column_history::SequenceChanges,
    ) -> error::Result<()> {
        self.execute(|catalog| self.apply_persistence(catalog.alter_sequence(name, changes)?))
    }

    pub fn set_sequence_persistence(
        &self,
        name: TableName<'_>,
        unlogged: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            self.apply_persistence(catalog.stage_sequence_persistence(name, unlogged)?)
        })
    }

    pub(super) fn apply_persistence(&self, change: catalog::PersistenceChange) -> error::Result<()> {
        for sequence in change.sequences {
            self.install_counter(sequence)?;
        }
        if let Some((tablet, revision)) = change.table {
            self.storage
                .stage_revision(tablet, revision)?;
        }
        Ok(())
    }

    pub fn truncate_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.truncate_tables(&[(name.into(), false)], false, false, |_, _| Ok(())).map(drop)
    }

    pub fn truncate_tables(
        &self,
        names: &[(TableName<'_>, bool)],
        restart: bool,
        cascade: bool,
        mut fire: impl FnMut(catalog::Oid, bool) -> error::Result<()>,
    ) -> error::Result<Vec<String>> {
        self.execute(|catalog| {
            let mut targets = catalog.truncate_targets(names, restart, cascade)?;
            for edit in &targets.tables {
                self.check_relation_use(edit.columns().oid(), edit.columns().name(), "TRUNCATE")?;
            }
            for &oid in &targets.triggers {
                fire(oid, true)?;
            }
            for sequence in catalog.restart_truncated_sequences(&mut targets)? {
                self.install_counter(sequence)?;
            }
            for mut edit in targets.tables {
                let table = edit.table();
                let old = table.tablets().collect::<Vec<_>>();
                self.retire(&old)?;
                let new = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
                edit.replace_tablets(&new)?;
                catalog.stage_table(edit, TableChange::Storage)?;
            }
            for oid in targets.triggers {
                fire(oid, false)?;
            }
            Ok(targets.cascaded)
        })
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn reset_unlogged_sequence(&self, name: TableName<'_>) -> error::Result<()> {
        self.execute(|catalog| self.install_counter(catalog.reset_unlogged_sequence(name)?))
    }
}
