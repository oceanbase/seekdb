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

//! Database-wide foreign-data wrappers and servers without handlers.
use super::*;
use catalog_storage::{
    ObjectLockKind::SchemaMember,
    ObjectLockMode::{AccessExclusive, AccessShare},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ForeignObject {
    Wrapper,
    Server,
}

impl ForeignObject {
    pub fn label(self) -> &'static str {
        match self {
            Self::Wrapper => "foreign-data wrapper",
            Self::Server => "server",
        }
    }
}

impl CatalogEdit<'_> {
    pub fn create_foreign_object(&self, name: &str, wrapper: Option<&str>) -> Result<(), Error> {
        check_name(name)?;
        let w = self.writer();
        if !self.superuser()? {
            return Err(Error::PermissionDenied(if wrapper.is_some() {
                "create server"
            } else {
                "create foreign-data wrapper"
            }));
        }
        if let Some(wrapper) = wrapper {
            if w.read
                .lookup::<ForeignServer>(Oid(549), name.as_bytes())?
                .is_some()
            {
                return Err(Error::MemberExists("server", name.into()));
            }
            let fdw = w
                .read
                .lookup::<ForeignDataWrapper>(Oid(548), wrapper.as_bytes())?
                .ok_or_else(|| Error::MissingMember("foreign-data wrapper", wrapper.into()))?;
            self.lock_record(&fdw, SchemaMember, AccessShare)?;
            let oid = w.oid()?;
            w.change_owned(
                None,
                Some(&ForeignServer {
                    oid,
                    srvname: name.into(),
                    srvowner: self.actor,
                    srvfdw: fdw.oid,
                    srvtype: None,
                    srvversion: None,
                    srvacl: None,
                    srvoptions: None,
                }),
            )?;
            w.record_dependency(
                ObjectAddress::whole(ForeignServer::DEF.oid, oid),
                ObjectAddress::whole(ForeignDataWrapper::DEF.oid, fdw.oid),
                DependencyKind::Normal,
            )
        } else {
            if w.read
                .lookup::<ForeignDataWrapper>(Oid(548), name.as_bytes())?
                .is_some()
            {
                return Err(Error::MemberExists("foreign-data wrapper", name.into()));
            }
            w.change_owned(
                None,
                Some(&ForeignDataWrapper {
                    oid: w.oid()?,
                    fdwname: name.into(),
                    fdwowner: self.actor,
                    fdwhandler: Oid::INVALID,
                    fdwvalidator: Oid::INVALID,
                    fdwacl: None,
                    fdwoptions: None,
                }),
            )
        }
    }

    pub fn lock_foreign_object(
        &self,
        kind: ForeignObject,
        name: &str,
    ) -> Result<Option<ObjectAddress>, Error> {
        let read = self.writer().read;
        let (address, owner) = match kind {
            ForeignObject::Wrapper => {
                let Some(row) = read.lookup::<ForeignDataWrapper>(Oid(548), name.as_bytes())?
                else {
                    return Ok(None);
                };
                self.lock_record(&row, SchemaMember, AccessExclusive)?;
                (
                    ObjectAddress::whole(ForeignDataWrapper::DEF.oid, row.oid),
                    row.fdwowner,
                )
            }
            ForeignObject::Server => {
                let Some(row) = read.lookup::<ForeignServer>(Oid(549), name.as_bytes())? else {
                    return Ok(None);
                };
                self.lock_record(&row, SchemaMember, AccessExclusive)?;
                (
                    ObjectAddress::whole(ForeignServer::DEF.oid, row.oid),
                    row.srvowner,
                )
            }
        };
        if !self.superuser()? && owner != self.actor {
            return Err(Error::NotOwner(kind.label(), name.into()));
        }
        Ok(Some(address))
    }
}

impl CatalogEdit<'_> {
    pub fn stage_foreign_table(
        &self,
        name: TableName<'_>,
        definition: TableDefinition<'_>,
        server: &str,
    ) -> Result<crate::Relation, Error> {
        let w = self.writer();
        let server = w
            .read
            .lookup::<ForeignServer>(Oid(549), server.as_bytes())?
            .ok_or_else(|| Error::MissingMember("server", server.into()))?;
        if !self.superuser()? && self.actor != server.srvowner {
            return Err(Error::RelationPermission("foreign server", server.srvname));
        }
        self.lock_record(&server, SchemaMember, AccessShare)?;
        let schema = definition.schema;
        if schema.primary_key().is_some()
            || !definition.indexes.is_empty()
            || definition.unlogged
            || !definition.options.is_empty()
            || temporary_schema(name.schema)
        {
            return Err(Error::UnsupportedConstraint);
        }
        self.validate_and_lock_columns(None, schema)?;
        let mut class = Class::relation(
            w.oid()?,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            LocalTabletId(0),
            "f",
            w.oid()?,
            schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .count(),
        );
        self.catalog
            .lock_relation(self.tx, class.oid, AccessExclusive, false)?;
        class.relowner = self.actor;
        class._generation = schema.generation.into();
        w.insert_relation(&class)?;
        self.write_attributes(&class, schema, definition.not_null, None)?;
        w.insert(&ForeignTable {
            ftrelid: class.oid,
            ftserver: server.oid,
            ftoptions: None,
        })?;
        w.record_dependency(
            ObjectAddress::relation(class.oid),
            ObjectAddress::whole(ForeignServer::DEF.oid, server.oid),
            DependencyKind::Normal,
        )?;
        crate::Relation::foreign_definition(&class, schema, name.schema)
    }

    pub fn lock_foreign_table(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self
            .lock_definition(name, &["f"], AccessExclusive)
            .map_err(|error| match error {
                Error::WrongObjectType => {
                    Error::WrongRelationKind(name.table.into(), "foreign table")
                }
                other => other,
            })?;
        Ok(ObjectAddress::relation(class.oid))
    }
}

impl Reader<'_> {
    pub(crate) fn missing_foreign_handler(self, id: Oid) -> Result<Error, Error> {
        let table = self.require::<ForeignTable>(id)?;
        let server = self.require::<ForeignServer>(table.ftserver)?;
        let wrapper = self.require::<ForeignDataWrapper>(server.srvfdw)?;
        Ok(Error::MissingForeignHandler(wrapper.fdwname))
    }
}
