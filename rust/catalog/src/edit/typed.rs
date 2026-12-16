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

//! A typed table retains its own row identity. The normal dependency on
//! its declared composite type controls DROP and ALTER TYPE propagation.
use super::*;
use catalog_storage::ObjectLockMode::{AccessExclusive, AccessShare};

impl CatalogEdit<'_> {
    fn typed_source(&self, name: TableName<'_>) -> Result<Class, Error> {
        self.lock_checked(name, &["c"], AccessShare, |class| {
            self.require_type_usage(&self.bound_type(class.reltype)?)
        })
    }

    pub fn typed_schema(&self, name: TableName<'_>) -> Result<VersionedColumns, Error> {
        let source = self.typed_source(name)?;
        let schema = self.writer().read.column_schema(&source)?;
        let mut columns = vec![catalog_types::native_table::row_id()];
        columns.extend(
            schema
                .columns
                .into_iter()
                .filter(|c| c.lifetime.contains(schema.generation) && c.definition.visible)
                .map(|c| c.definition),
        );
        Ok(VersionedColumns::initial(columns))
    }

    pub fn set_table_type(
        &self,
        name: TableName<'_>,
        expected: Option<RelationVersion>,
        source: Option<TableName<'_>>,
    ) -> Result<(), Error> {
        let class = match expected {
            Some(version) => self.lock_expected_relation(name, version, AccessExclusive, &["r"])?,
            None => self.lock_class(name, "r", AccessExclusive)?,
        };
        let w = self.writer();
        let mut next = class.clone();
        next.reloftype = match source {
            Some(ty) => {
                let owner = self.typed_source(ty)?;
                if !w.read.inheritance_links(class.oid)?.is_empty() {
                    return Err(Error::TypedTable("typed tables cannot inherit".into()));
                }
                w.read.validate_table_type(&class, &owner)?;
                owner.reltype
            }
            None if class.reloftype == Oid::INVALID => {
                return Err(Error::TypedTable(format!(
                    r#""{}" is not a typed table"#,
                    name.table
                )))
            }
            None => Oid::INVALID,
        };
        if class.reloftype == next.reloftype {
            return Ok(());
        }
        let address = ObjectAddress::relation(class.oid);
        if class.reloftype != Oid::INVALID {
            let previous = w
                .read
                .outgoing(address)?
                .into_iter()
                .find(|d| {
                    d.refclassid == TypeDefinition::DEF.oid
                        && d.refobjid == class.reloftype
                        && d.deptype == "n"
                        && d.objsubid == 0
                })
                .ok_or(Error::InvalidCatalog)?;
            w.remove(&previous)?;
        }
        if next.reloftype != Oid::INVALID {
            w.record_dependency(
                address,
                ObjectAddress::row_type(next.reloftype),
                DependencyKind::Normal,
            )?;
        }
        next._revision = class._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        w.change(Some(&class), Some(&next))?;
        Ok(())
    }

    pub fn typed_tables(&self, name: TableName<'_>) -> Result<Vec<(String, String)>, Error> {
        let source = self.lock_class(name, "c", AccessExclusive)?;
        let reader = self.writer().read;
        let mut targets = Vec::new();
        for dep in reader.incoming(ObjectAddress::row_type(source.reltype))? {
            if dep.classid != Class::DEF.oid || dep.objsubid != 0 {
                continue;
            }
            let table = reader.require::<Class>(dep.objid)?;
            if table.reloftype != source.reltype {
                continue;
            }
            let ns = reader.require::<Namespace>(table.relnamespace)?;
            targets.push((table.oid, ns.nspname, table.relname));
        }
        targets.sort_by_key(|(id, ..)| *id);
        let mut result = Vec::new();
        for (id, schema, table) in targets {
            let current = self.lock_class(
                TableName {
                    schema: &schema,
                    table: &table,
                },
                "r",
                AccessExclusive,
            )?;
            if current.oid != id || current.reloftype != source.reltype {
                return Err(Error::InvalidCatalog);
            }
            result.push((schema, table));
        }
        Ok(result)
    }
}

impl Reader<'_> {
    pub(crate) fn validate_table_type(&self, table: &Class, owner: &Class) -> Result<(), Error> {
        if table.relkind != "r" || owner.relkind != "c" {
            return Err(Error::InvalidCatalog);
        }
        // Both relations can have independent holes in pg_attribute.
        let mut actual = self
            .attributes(table.oid)?
            .into_iter()
            .filter(|a| a.attisdropped == 0);
        for field in self
            .attributes(owner.oid)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
        {
            let Some(column) = actual.next() else {
                return Err(Error::InheritanceMismatch(format!(
                    r#"table is missing column "{}""#,
                    field.attname
                )));
            };
            if column.attname != field.attname {
                return Err(Error::InheritanceMismatch(format!(
                    r#"table has column "{}" where type requires "{}""#,
                    column.attname, field.attname
                )));
            }
            if column.atttypid != field.atttypid
                || column.atttypmod != field.atttypmod
                || column.attcollation != field.attcollation
            {
                return Err(Error::InheritanceMismatch(format!(
                    r#"table "{}" has different type for column "{}""#,
                    table.relname, field.attname
                )));
            }
        }
        if let Some(extra) = actual.next() {
            return Err(Error::InheritanceMismatch(format!(
                r#"table has extra column "{}""#,
                extra.attname
            )));
        }
        Ok(())
    }
}
