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

pub struct InlineIndex {
    pub generated: bool,
    pub name: Vec<u8>,
    /// Zero-based position among the declared columns, excluding hidden keys.
    pub slot: usize,
    pub unique: bool,
}

/// Names are scoped to this definition, never to the transaction.
pub struct TableDefinition<'a> {
    pub schema: &'a VersionedColumns,
    pub primary_name: Option<&'a str>,
    pub indexes: &'a [InlineIndex],
    pub not_null: &'a [NotNullName],
}

impl<'a> From<&'a VersionedColumns> for TableDefinition<'a> {
    fn from(schema: &'a VersionedColumns) -> Self {
        Self {
            schema,
            primary_name: None,
            indexes: &[],
            not_null: &[],
        }
    }
}

impl CatalogEdit<'_> {
    pub fn require_vacant_table(&self, name: TableName<'_>) -> Result<(), Error> {
        check_name(name.table)?;
        let r = self.writer().read;
        let ns = self.lock_namespace(r, name.schema, false)?;
        if r.class(name.table, ns.oid)?.is_some() {
            return Err(Error::TableExists);
        }
        if r.lookup::<TypeDefinition>(Oid(2704), &qualified(name.table, ns.oid))?.is_some() {
            return Err(Error::TypeExists);
        }
        Ok(())
    }

    pub fn stage_create_table(
        &self,
        name: TableName<'_>,
        definition: TableDefinition<'_>,
        tablets: &[TabletId],
    ) -> Result<(), Error> {
        let TableDefinition {
            schema,
            primary_name,
            indexes,
            not_null,
        } = definition;
        let [tablet, roots @ ..] = tablets else {
            return Err(Error::InvalidCatalog);
        };
        if indexes.len() != roots.len() {
            return Err(Error::InvalidCatalog);
        }
        let w = self.writer();
        let mut class = Class::relation(
            w.oid()?,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            w.read.db.local_tablet(*tablet)?,
            "r",
            w.oid()?,
            schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .count(),
        );
        let primary = schema.primary_key().is_some();
        class.relhasindex = (primary || !indexes.is_empty()).into();
        w.insert_relation(&class)?;
        w.attributes(
            self.catalog.resolver(self.snapshot),
            &class,
            schema,
            not_null,
        )?;
        if primary {
            w.add_primary(&class, schema, primary_name)?;
        }
        for (index, tablet) in indexes.iter().zip(roots) {
            let column = schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .nth(index.slot)
                .ok_or(Error::InvalidCatalog)?;
            let name = std::str::from_utf8(&index.name).map_err(|_| Error::InvalidCatalog)?;
            let name = w.object_name(
                &class,
                name,
                index.generated,
                if index.unique {
                    NameScope::Both
                } else {
                    NameScope::Relation
                },
            )?;
            let role = if index.unique {
                IndexRole::Constraint
            } else {
                IndexRole::Ordinary
            };
            let relation = Class::relation(
                w.oid()?,
                &name,
                class.relnamespace,
                w.read.db.local_tablet(*tablet)?,
                "i",
                Oid::INVALID,
                1,
            );
            w.add_index(&class, relation, role, index.slot + 1, column)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn insert_relation(self, class: &Class) -> Result<(), Error> {
        self.insert(class)?;
        self.insert(&class.row_type())?;
        let relation = ObjectAddress::relation(class.oid);
        self.record_dependency(
            relation,
            ObjectAddress::namespace(class.relnamespace),
            DependencyKind::Normal,
        )?;
        self.record_dependency(
            ObjectAddress::type_definition(class.reltype),
            relation,
            DependencyKind::Internal,
        )?;
        Ok(())
    }
}
