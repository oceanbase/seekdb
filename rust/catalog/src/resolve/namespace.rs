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

//! SQL namespace policy. The first matching pg_class row wins, regardless
//! of its kind. Only the consumer decides whether it can open that object.
use super::*;

const SYSTEM: &str = "pg_catalog";

#[derive(Clone, Copy)]
pub struct SearchPath<'a> {
    configured: &'a [String],
    user: &'a str,
}

impl<'a> SearchPath<'a> {
    pub fn new(configured: &'a [String], user: &'a str) -> Self {
        Self { configured, user }
    }

    pub(crate) fn empty() -> Self {
        Self::new(&[], "")
    }

    fn explicit(self) -> impl Iterator<Item = &'a str> {
        self.configured
            .iter()
            .map(move |s| if s == "$user" { self.user } else { s.as_str() })
    }

    fn lookup(self, schema: &'a str) -> impl Iterator<Item = &'a str> {
        let qualified = !schema.is_empty();
        let implicit = !qualified && !self.explicit().any(|ns| ns == SYSTEM);
        qualified
            .then_some(schema)
            .into_iter()
            .chain(implicit.then_some(SYSTEM))
            .chain(self.explicit().take_while(move |_| !qualified))
    }
}

/// A name and pg_class tuple selected on one snapshot. The descriptor cache
/// stores the relation by OID, independently of the schema's current name.
pub struct ResolvedRelation<'s, 'n> {
    reader: Reader<'s>,
    name: TableName<'n>,
    class: Class,
}

impl<'s, 'p> Resolver<'s, 'p> {
    pub fn with_search_path<'a>(self, path: SearchPath<'a>) -> Resolver<'s, 'a> {
        Resolver {
            reader: self.reader,
            path,
        }
    }

    /// User-defined routines and operators are not registered yet. The
    /// system namespace is always searchable unless a qualifier excludes it.
    pub fn builtin_namespace(self, schema: Option<&str>) -> Result<bool> {
        match schema {
            None => Ok(true),
            Some(name) => {
                Ok(self.reader.namespace(name)?.ok_or(Error::SchemaNotFound)? == PG_CATALOG)
            }
        }
    }

    pub fn builtin_type(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.named_type(PG_CATALOG, name)?.and_then(Oid::as_builtin))
    }

    pub fn type_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.lookup_oid(schema, |ns| self.named_type(ns, name))
    }

    fn named_type(self, ns: Oid, name: &str) -> Result<Option<Oid>> {
        let Some(row) = self.reader.lookup::<TypeDefinition>(Oid(2704), &qualified(name, ns))?
        else {
            return Ok(None);
        };
        if row.typname != name || row.typnamespace != ns {
            return Err(Error::InvalidCatalog);
        }
        row.validate(self.reader)?;
        Ok(Some(row.oid))
    }

    pub fn collation_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.lookup_oid(schema, |ns| {
            // Prefer a UTF-8 specific definition over an encoding-independent one.
            for encoding in [6, -1] {
                let key = collation_key(name, encoding, ns);
                if let Some(row) = self.reader.lookup::<Collation>(Oid(3164), &key)? {
                    if row.collname != name || row.collnamespace != ns || row.collencoding != encoding {
                        return Err(Error::InvalidCatalog);
                    }
                    row.validate()?;
                    return Ok(Some(row.oid));
                }
            }
            Ok(None)
        })
    }

    fn lookup_oid(
        self,
        schema: Option<&str>,
        lookup: impl Fn(Oid) -> Result<Option<Oid>>,
    ) -> Result<Option<Oid>> {
        for namespace in self.path.lookup(schema.unwrap_or_default()) {
            let Some(ns) = self.reader.namespace(namespace)? else {
                if schema.is_some() {
                    return Err(Error::SchemaNotFound);
                }
                continue;
            };
            if let Some(oid) = lookup(ns)? {
                return Ok(Some(oid));
            }
        }
        Ok(None)
    }

    /// Creation and current_schema omit the implicit pg_catalog entry.
    pub fn current_schema(self) -> Result<Option<&'p str>> {
        for schema in self.path.explicit() {
            if self.reader.namespace(schema)?.is_some() {
                return Ok(Some(schema));
            }
        }
        Ok(None)
    }

    pub fn creation_target<'a>(self, name: TableName<'a>) -> Result<TableName<'a>>
    where
        'p: 'a,
    {
        let schema = if name.schema.is_empty() {
            self.current_schema()?.ok_or(Error::SchemaNotFound)?
        } else {
            self.reader
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?;
            name.schema
        };
        Ok(TableName { schema, ..name })
    }

    pub fn relation<'a>(self, name: TableName<'a>) -> Result<Option<ResolvedRelation<'s, 'a>>>
    where
        'p: 'a,
    {
        check_name(name.table)?;
        for schema in self.path.lookup(name.schema) {
            let Some(ns) = self.reader.namespace(schema)? else {
                continue;
            };
            if let Some(class) = self.reader.class(name.table, ns)? {
                return Ok(Some(ResolvedRelation {
                    reader: self.reader,
                    name: TableName { schema, ..name },
                    class,
                }));
            }
        }
        Ok(None)
    }
}

impl<'n> ResolvedRelation<'_, 'n> {
    pub fn name(&self) -> TableName<'n> {
        self.name
    }

    /// The `pg_class` OID of the resolved relation.
    pub fn oid(&self) -> Oid {
        self.class.oid
    }

    pub fn relkind(&self) -> &str {
        &self.class.relkind
    }

    /// The owning role of the resolved relation.
    pub fn owner(&self) -> Oid {
        self.class.relowner
    }

    /// Read the stored rule with the same snapshot and cache as pg_class.
    pub fn view_query(&self) -> Result<query::Query<'static>> {
        if self.class.relkind != "v" {
            return Err(Error::WrongObjectType);
        }
        self.reader.view_definition(&self.class).map(|(query, _)| query)
    }

    pub fn table(&self) -> Result<Table> {
        if self.class.relkind != "r" {
            return Err(Error::WrongObjectType);
        }
        if self.class.relnamespace != PG_CATALOG {
            return self.reader.open(&self.class);
        }
        // Bootstrap fixes the physical codecs and private slots. Resolve the
        // visible SQL declarations from the same snapshot as pg_class.
        let reader = self.reader;
        let d = TABLES
            .iter()
            .find(|d| d.oid == self.class.oid)
            .ok_or(Error::InvalidCatalog)?;
        let tablet = d.tablet(reader.db);
        let mut schema = (d.schema)();
        let mut attrs = reader.table_attributes(&self.class)?.into_iter();
        for column in schema.columns.iter_mut().filter(|c| c.definition.visible) {
            let a = attrs.next().ok_or(Error::InvalidCatalog)?;
            if a._id != column.definition.id
                || a.attname.as_bytes() != column.definition.name
                || a.attisdropped != 0
            {
                return Err(Error::InvalidCatalog);
            }
            column.definition.sql_type = Some(a.declaration(reader.resolver())?);
        }
        if attrs.next().is_some() {
            return Err(Error::InvalidCatalog);
        }
        let mut indexes = Vec::new();
        for index in d.indexes.iter().filter(|i| !i.primary || i.keys.len() > 1) {
            let key = index.keys.first().ok_or(Error::InvalidCatalog)?;
            let column = &schema
                .columns
                .iter()
                .find(|c| c.definition.visible && c.definition.name == key.as_bytes())
                .ok_or(Error::InvalidCatalog)?
                .definition;
            let encoding = match column.data_type {
                catalog_types::column_history::ColumnKind::Varchar(_) => {
                    row_store::IndexEncoding::NamePrefix
                }
                _ if index.primary => row_store::IndexEncoding::PackedColumn,
                _ => row_store::IndexEncoding::BigEndianPrefix,
            };
            indexes.push(Index {
                oid: index.oid,
                encoding,
                tablet: d.index_tablet(reader.db, index),
                column: column.storage.id,
                name: index.name.as_bytes().to_vec(),
                unique: index.unique,
            });
        }
        Ok(Table {
            name: d.name.into(),
            primary_name: None,
            oid: d.oid,
            tablet,
            revision: NonZeroU64::MIN,
            schema,
            indexes,
        })
    }

    pub fn open(&self) -> Result<Relation> {
        let load = || self.table()?.into_descriptor();
        let descriptor = match self.reader.cache {
            Some(cache) => cache.load(
                self.reader.snapshot,
                Class::DEF.tablet(self.reader.db),
                &row_store::key(i64::from(self.class.oid)),
                load,
            )?,
            None => load()?,
        };
        Ok(descriptor.in_schema(self.name.schema))
    }
}

impl Relation {
    pub fn is_system(&self) -> bool {
        self.schema_name.as_ref() == SYSTEM
    }
}
