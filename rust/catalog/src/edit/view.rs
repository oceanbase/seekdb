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
use query::{codec, Query};

pub enum ViewChange<'a> {
    Rename(&'a str),
    RenameColumn(&'a str, &'a str),
    SetSchema(&'a str),
}

impl Reader<'_> {
    /// Existing output slots retain their identities, defaults, comments and
    /// ACLs. Only the row type contract is supplied by the replacement rule.
    fn check_view_columns(self, old: &[Attribute], new: &[Attribute]) -> Result<(), Error> {
        if new.len() < old.len() {
            return Err(Error::DropViewColumns);
        }
        let resolver = self.resolver();
        for (before, after) in old.iter().zip(new) {
            let name = &before.attname;
            if *name != after.attname {
                return Err(Error::RenameViewColumn(name.clone(), after.attname.clone()));
            }
            if before.atttypid != after.atttypid || before.atttypmod != after.atttypmod {
                let label = |a: &Attribute| resolver.format_type(a.atttypid, Some(a.atttypmod as i32));
                return Err(Error::ChangeViewColumnType(name.clone(), label(before)?, label(after)?));
            }
            if before.attcollation != after.attcollation {
                return Err(Error::ChangeViewColumnCollation(
                    name.clone(),
                    resolver.collation_name(before.attcollation)?,
                    resolver.collation_name(after.attcollation)?,
                ));
            }
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn stage_create_view(
        &self,
        name: TableName<'_>,
        query: Query<'_>,
        replace: bool,
        options: &[crate::RelationOption<'_>],
    ) -> Result<Option<RecordChange>, Error> {
        let w = self.writer();
        if query.projection.iter().any(|t| t.sql_type.as_ref().is_some_and(|ty| ty.record_fields().is_some())) {
            // Anonymous descriptors can live inside the definition, but
            // pg_attribute requires a named type for each exported field.
            return Err(Error::UnsupportedView);
        }
        let previous = match self.require_vacant_table(name) {
            Ok(()) => None,
            Err(Error::TableExists) if replace => {
                Some(self.lock_class(name, "v", catalog_storage::ObjectLockMode::AccessExclusive)?)
            }
            Err(e) => return Err(e),
        };
        let mut class = if let Some(old) = &previous {
            let mut new = old.clone();
            new._revision = old._revision.checked_add(1).ok_or(Error::IdExhausted)?;
            new
        } else {
            Class::relation(
                w.oid()?,
                name.table,
                w.read
                    .namespace(name.schema)?
                    .ok_or(Error::SchemaNotFound)?,
                LocalTabletId(0),
                "v",
                w.oid()?,
                query.projection.len(),
            )
        };
        if previous.is_none() {
            class.relowner = self.actor;
        } else {
            self.require_owner(&class)?;
        }
        if temporary_schema(name.schema) {
            class.relpersistence = "t".into();
        }
        class.reloptions = super::options::apply(None, options)?;
        if class.view_check_value().is_some() {
            crate::ViewMapping::validate_check(w.read, &query)?;
        }
        class.relnatts = query.projection.len().try_into()?;
        let attributes = query
            .projection
            .iter()
            .enumerate()
            .map(|(i, t)| Attribute::view_output(class.oid, i, t))
            .collect::<Result<Vec<_>, _>>()?;
        let (bytes, references) = self.encode_view(query)?;
        let mut change = None;
        let old_rule = if let Some(old) = &previous {
            let columns = w.read.attributes(old.oid)?;
            w.read.check_view_columns(&columns, &attributes)?;
            if attributes.len() > columns.len() {
                let width = columns.len();
                let mut projection: Vec<_> = (0..width).map(Some).collect();
                projection.resize(attributes.len(), None);
                let fields = attributes.iter().map(|a| a.type_ref(w.read))
                    .collect::<Result<Vec<_>, _>>()?;
                change = Some(self.plan_records(old, width, projection, false, &fields)?);
            }
            w.change(Some(old), Some(&class))?;
            Some(w.read.select_rule(old)?)
        } else {
            w.insert_relation(&class)?;
            None
        };
        let rule = Rewrite::select(
            match &old_rule {
                Some(old) => old.oid,
                None => w.oid()?,
            },
            class.oid,
            String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?,
        );
        let existing = previous.as_ref().map_or(0, |c| c.relnatts as usize);
        for attribute in attributes.iter().skip(existing) {
            w.insert(attribute)?;
        }
        if old_rule.is_some() {
            for dependency in w.read.outgoing(ObjectAddress::rule(rule.oid))? {
                w.remove(&dependency)?;
            }
        }
        w.change(old_rule.as_ref(), Some(&rule))?;
        for edge in rule.dependencies(&references)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        Ok(change)
    }

    fn encode_view(&self, query: Query<'_>) -> Result<(Vec<u8>, codec::References), Error> {
        let w = self.writer();
        // Catalog scans render every view in their snapshot. Reject an
        // unsupported definition here, before it can break unrelated scans.
        w.read.resolver().render_view(&query, false)?;
        let (bytes, references) =
            codec::encode_definition(query, &w.read.resolver()).map_err(|error| match error {
                codec::Error::Catalog(e) => e,
                _ => Error::UnsupportedView,
            })?;
        self.lock_references(&references)?;
        Ok((bytes, references))
    }

    // CTAS has established the storage and column layout in this transaction.
    // Attach the same OID-bound SELECT rule as an ordinary view before publication.
    pub fn materialize_view(&self, name: TableName<'_>, query: Query<'_>, populated: bool) -> Result<(), Error> {
        let class = self.lock_class(name, "r", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let (bytes, refs) = self.encode_view(query)?;
        let rule = Rewrite::select(w.oid()?, class.oid,
            String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?);
        let mut next = class.clone();
        next.relkind = "m".into();
        next.relhasrules = 1;
        next.relispopulated = populated.into();
        next.relreplident = "n".into();
        w.change(Some(&class), Some(&next))?;
        w.insert(&rule)?;
        for edge in rule.dependencies(&refs)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        Ok(())
    }

    pub fn refresh_target(&self, name: TableName<'_>, concurrently: bool)
        -> Result<(TableEdit, Oid, Query<'static>, bool), Error>
    {
        use catalog_storage::ObjectLockMode;
        let mode = if concurrently { ObjectLockMode::Exclusive } else { ObjectLockMode::AccessExclusive };
        let class = self.lock_with_privilege(name, &["m"], mode,
            sql_types::postgres::acl::Privileges::MAINTAIN)?;
        let owner = class.relowner;
        let (definition, _) = self.writer().read.view_definition(&class)?;
        let populated = class.relispopulated != 0;
        Ok((self.open_locked(class, name.schema)?, owner, definition, populated))
    }

    pub fn lock_materialized_view_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "m", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }

    pub fn stage_alter_view(
        &self,
        name: TableName<'_>,
        change: ViewChange<'_>,
    ) -> Result<(), Error> {
        let old = self.lock_class(name, "v", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let mut new = old.clone();
        let w = self.writer();
        new._revision = old._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        match change {
            ViewChange::Rename(dest) => {
                self.require_vacant_table(TableName {
                    schema: name.schema,
                    table: dest,
                })?;
                new.relname = dest.into();
            }
            ViewChange::SetSchema(dest) => {
                if dest == name.schema {
                    return Ok(());
                }
                self.require_vacant_table(TableName {
                    schema: dest,
                    table: name.table,
                })?;
                new.relnamespace = w.read.namespace(dest)?.ok_or(Error::SchemaNotFound)?;
                let object = ObjectAddress::relation(old.oid);
                let dependency = w
                    .read
                    .outgoing(object)?
                    .into_iter()
                    .find(|d| d.refclassid == Namespace::DEF.oid && d.refobjid == old.relnamespace)
                    .ok_or(Error::InvalidCatalog)?;
                w.remove(&dependency)?;
                w.record_dependency(
                    object,
                    ObjectAddress::namespace(new.relnamespace),
                    DependencyKind::Normal,
                )?;
            }
            ViewChange::RenameColumn(src, dest) => {
                check_name(dest)?;
                let attrs = w.read.attributes(old.oid)?;
                let before = attrs
                    .iter()
                    .find(|a| a.attname == src)
                    .ok_or(Error::MissingColumn)?;
                if attrs.iter().any(|a| a.attname == dest) {
                    return Err(Error::DuplicateColumn);
                }
                let mut after = before.clone();
                after.attname = dest.into();
                w.change(Some(before), Some(&after))?;
            }
        }
        if old.relname != new.relname || old.relnamespace != new.relnamespace {
            w.rename_row_type(&new)?;
        }
        w.change(Some(&old), Some(&new))
    }

    /// Attach the SELECT rule after the heap and its row type are staged.
    pub fn materialize(
        &self, name: TableName<'_>, query: Query<'_>, populated: bool,
    ) -> Result<(), Error> {
        let w = self.writer();
        let old = self.lock_class(name, "r", catalog_storage::ObjectLockMode::AccessExclusive)?;
        w.read.resolver().render_view(&query, false)?;
        let (bytes, references) = codec::encode_definition(query, &w.read.resolver()).map_err(|error| match error {
            codec::Error::Catalog(e) => e,
            _ => Error::UnsupportedView,
        })?;
        self.lock_references(&references)?;
        let rule = Rewrite::select(w.oid()?, old.oid, String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?);
        let mut next = old.clone();
        next.relkind = "m".into();
        next.relhasrules = 1;
        next.relispopulated = populated.into();
        w.change(Some(&old), Some(&next))?;
        w.insert(&rule)?;
        for edge in rule.dependencies(&references)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        w.invalidate_relation(old.oid)
    }

    pub fn lock_refresh(
        &self, name: TableName<'_>,
    ) -> Result<(TableEdit, Query<'static>), Error> {
        let class = self.lock_with_privilege(name, &["m"], catalog_storage::ObjectLockMode::AccessExclusive,
            sql_types::postgres::acl::Privileges::MAINTAIN)?;
        let (query, _) = self.writer().read.view_definition(&class)?;
        Ok((self.open_locked(class, name.schema)?, query))
    }

    pub fn set_populated(&self, oid: Oid, populated: bool) -> Result<(), Error> {
        let w = self.writer();
        let old = w.read.require::<Class>(oid)?;
        if old.relkind != "m" { return Err(Error::WrongObjectType); }
        let mut next = old.clone();
        next.relispopulated = populated.into();
        if old != next {
            w.change(Some(&old), Some(&next))?;
            w.invalidate_relation(oid)?;
        }
        Ok(())
    }

    pub fn lock_materialized_view_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "m", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }

    pub fn lock_view_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "v", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }
}
