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

use super::*;

impl CatalogEdit<'_> {
    pub fn require_vacant_table(&self, name: TableName<'_>) -> Result<(), Error> {
        if name.schema == "pg_catalog" {
            return Err(Error::ProtectedCreation(name.schema.into(), name.table.into()));
        }
        self.require_vacant_name(name)
    }

    pub(super) fn require_vacant_name(&self, name: TableName<'_>) -> Result<(), Error> {
        check_name(name.table)?;
        let r = self.writer().read;
        let ns = self.relation_namespace(r, name.schema)?;
        self.require_schema_create(ns, name.schema)?;
        if r.class(name.table, ns)?.is_some() {
            return Err(Error::TableExists);
        }
        Ok(())
    }

    pub fn stage_composite(
        &self,
        name: TableName<'_>,
        schema: &VersionedColumns,
    ) -> Result<(), Error> {
        self.require_vacant_table(name)?;
        self.validate_and_lock_columns(None, schema)?;
        let w = self.writer();
        let mut class = Class::relation(
            w.oid()?,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            LocalTabletId(0),
            "c",
            w.oid()?,
            schema.columns.len(),
        );
        class.relowner = self.actor;
        w.insert_relation(&class)?;
        self.attributes(&class, schema, &[])
    }

    pub fn stage_create_table(
        &self,
        name: TableName<'_>,
        definition: TableDefinition<'_>,
        tablets: &[NewRelation],
    ) -> Result<(), Error> {
        self.insert_table(name, definition, tablets, None)
    }
    pub(super) fn insert_table(
        &self,
        name: TableName<'_>,
        definition: TableDefinition<'_>,
        tablets: &[NewRelation],
        parent: Option<(&Class, &crate::partition::Bound, &[NotNullName])>,
    ) -> Result<(), Error> {
        let TableDefinition {
            options,
            unlogged,
            schema,
            primary_name,
            primary_include,
            indexes,
            not_null,
        } = definition;
        self.validate_and_lock_columns(None, schema)?;
        let [base, roots @ ..] = tablets else {
            return Err(Error::InvalidCatalog);
        };
        if indexes.len() != roots.len() {
            return Err(Error::InvalidCatalog);
        }
        let w = self.writer();
        // Reserve the new relation's identity through commit as well as
        // its namespace entry, including before any subsequent table DML.
        self.catalog.lock_relation(
            self.tx, base.oid, catalog_storage::ObjectLockMode::AccessExclusive, false,
        )?;
        let mut class = Class::relation(
            base.oid,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            w.read.db.local_tablet(base.tablet)?,
            "r",
            w.oid()?,
            schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .count(),
        );
        class.relowner = self.actor;
        class.reloptions = options::apply(None, options)?;
        class._generation = schema.generation.into();
        if temporary_schema(name.schema) {
            class.relpersistence = "t".into();
        } else if unlogged {
            class.relpersistence = "u".into();
        }
        if let Some((owner, bound, _)) = parent {
            w.inherit_triggers(owner, &mut class, None)?;
            w.inherit(owner, &mut class, bound)?;
        }
        let primary = schema.primary_key().is_some();
        class.relhasindex = (primary || !indexes.is_empty()).into();
        if indexes.iter().any(|i| i.timing != crate::ConstraintTiming::Immediate) {
            class.relhastriggers = 1;
        }
        w.reconcile_toast(&mut class, schema, false)?;
        w.insert_relation(&class)?;
        self.write_attributes(&class, schema, not_null, parent.map(|(_, _, names)| names))?;
        if primary {
            let inherited = if let Some((owner, _, _)) = parent {
                w.read.index_entries(owner.oid)?.iter().any(|idx| idx.indisprimary != 0)
            } else {
                false
            };
            w.add_primary(&class, schema, primary_name, primary_include, inherited)?;
        }
        for (index, tablet) in indexes.iter().zip(roots) {
            let index = w.define_inline_index(&class, schema, index, *tablet)?;
            w.insert_column_index(&class, schema, &index, index.unique)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn insert_relation(self, class: &Class) -> Result<(), Error> {
        use super::type_name::TypeOrigin;
        // CREATE TYPE owns a companion pg_class row. Only its type gets
        // default grants. CREATE TABLE has the opposite arrangement.
        let origin = if class.relkind == "c" {
            self.change_owned(None, Some(class))?;
            TypeOrigin::Declared
        } else {
            self.insert_with_defaults(class, class.relnamespace)?;
            TypeOrigin::Internal
        };
        self.insert_type_pair(class.row_type(), origin)?;
        let edge = class.row_type_dependency();
        self.record_dependency(
            edge.referenced,
            ObjectAddress::namespace(class.relnamespace),
            DependencyKind::Normal,
        )?;
        self.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        Ok(())
    }
}
