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

use crate::Ddl;
use catalog::TableName;

/// Resolve an existing relation and report its SQL name if it is absent.
pub(crate) fn require<'s, 'n>(
    resolver: catalog::Resolver<'s, 'n>,
    target: parser::TableReference<'n>,
) -> error::Result<catalog::ResolvedRelation<'s, 'n>> {
    let name = binding::declaration::table_name(target)?;
    resolver.relation(name)?.ok_or_else(|| sql_error::missing_relation(name.table))
}

/// The relation's own definition. Partition membership is supplied only
/// after its owner has been locked and the bound has been validated.
pub(crate) struct CreateTable<'a> {
    pub name: TableName<'a>,
    pub definition: catalog::TableDefinition<'a>,
    pub partition: Option<crate::PartitionKey<'a>>,
    pub expressions: crate::TableExpressions<'a>,
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn comment(&self, name: catalog::TableName<'_>, target: catalog::CommentTarget<'_>, text: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_comment(name, target, text)?))
    }

    pub(crate) fn create_table<'n, 'd>(
        &self,
        name: impl Into<TableName<'n>>,
        definition: impl Into<catalog::TableDefinition<'d>>,
    ) -> error::Result<catalog::Oid> {
        self.define_table(CreateTable {
            name: name.into(),
            definition: definition.into(),
            partition: None,
            expressions: Default::default(),
        })
    }

    pub(crate) fn define_table(&self, create: CreateTable<'_>) -> error::Result<catalog::Oid> {
        self.execute(|catalog| {
            catalog.require_vacant_table(create.name)?;
            self.stage_new_table(catalog, create, None).map(|(oid, _)| oid)
        })
    }

    /// Install attributes first so self-references see the new row type.
    /// New relations have neither old rows to scan nor children to alter.
    pub(crate) fn stage_new_table(
        &self,
        mut catalog: catalog::CatalogEdit<'_>,
        create: CreateTable<'_>,
        membership: Option<(&catalog::PartitionEdit, &catalog::partition::Bound)>,
    ) -> error::Result<(catalog::Oid, Vec<String>)> {
        let CreateTable { name, definition, partition, expressions } = create;
        catalog.reserve_constraints(
            expressions.checks.iter().filter_map(crate::CheckChange::explicit_name),
        );
        let schema = definition.schema;
        let parent = partition.is_some();
        let oid = if let Some(key) = partition {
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
            table.id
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
            roots[0].oid()
        };

        let mut merged = Vec::new();
        let inherited = membership.map(|(owner, _)| owner).filter(|owner| {
            owner.schema.columns.iter().any(|c| c.definition.generated && c.lifetime.contains(owner.schema.generation))
        });
        if !expressions.is_empty() || inherited.is_some() {
            let mut table = self.with_catalog(|catalog| {
                if parent {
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
        Ok((oid, merged))
    }

    pub(crate) fn create_identities(
        &self,
        name: TableName<'_>,
        schema: &catalog_types::native_table::VersionedColumns,
    ) -> error::Result<Vec<(u64, catalog::SequenceCounter)>> {
        if !schema.columns.iter().any(|column| {
            column.lifetime.contains(schema.generation)
                && column.definition.identity.as_ref()
                    .is_some_and(|identity| identity.sequence == catalog::Oid::INVALID)
        }) {
            return Ok(Vec::new());
        }
        self.with_catalog(|catalog| Ok(catalog.stage_identity_sequences(name, schema)?))
    }

    pub(crate) fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .stage_rename_table(from, to)
                .map_err(error::Error::from)
        })
    }

    pub(crate) fn rename_index(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, to: &str, index_syntax: bool,
    ) -> error::Result<()> {
        let mode = if index_syntax {
            catalog_storage::ObjectLockMode::ShareUpdateExclusive
        } else {
            catalog_storage::ObjectLockMode::AccessExclusive
        };
        self.execute(|catalog| Ok(catalog.rename_index(name, expected, to, mode)?))
    }

    pub(crate) fn rename_constraint(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, from: &str, to: &str, only: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_constraint(name, expected, from, to, only)?))
    }

    pub(crate) fn set_cluster_index(
        &self, name: TableName<'_>, expected: catalog::RelationVersion, index: Option<&str>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.set_cluster_index(name, expected, index)?))
    }

    pub(crate) fn alter_attribute_settings(
        &self,
        name: TableName<'_>,
        expected: catalog::Oid,
        changes: &[catalog::AttributeChange<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_attribute_settings(name, expected, changes)?))
    }

    pub(crate) fn alter_view_options(
        &self,
        name: TableName<'_>,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_view_options(name, options)?))
    }

    pub(crate) fn alter_options(
        &self,
        name: TableName<'_>,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_options(name, options)?))
    }

    pub(crate) fn set_persistence(&self, name: TableName<'_>, unlogged: bool) -> error::Result<()> {
        self.execute(|catalog| self.apply_persistence(catalog.stage_persistence(name, unlogged, None)?))
    }

    pub(crate) fn apply_persistence(&self, change: catalog::PersistenceChange) -> error::Result<()> {
        if let Some((tablet, revision)) = change.table {
            self.storage
                .stage_revision(tablet, revision)?;
        }
        Ok(())
    }
}
