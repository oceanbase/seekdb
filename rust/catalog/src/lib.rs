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

use catalog_types::native_table::VersionedColumns;
use catalog_storage::{Edit, View};
use storage_row::TabletId;
use std::num::NonZeroU64;

mod acl;
mod bootstrap;
mod cache;
mod integrity;
#[cfg(test)]
mod races;
pub use cache::Cache;
mod dependency;
pub use dependency::ObjectAddress;
use dependency::{DependencyEdge, DependencyKind};
mod directory;
pub use directory::{AdmissionGuard, Connection, Directory};
mod descriptor;
mod edit;
mod records;
pub use records::TypeDefinition;
mod resolve;
pub use resolve::{ResolvedRelation, Resolver, SearchPath};
mod storage;
use records::*;
use storage::*;

pub use acl::{
    aclcheck, pg_attribute_aclmask, pg_class_aclmask, pg_database_aclmask, pg_namespace_aclmask,
    require_role, RelationIdentity, RoleAttributes, RoleSet,
};
pub use acl::scram;
pub use edit::{
    CatalogEdit, ClusterEdit, ConstraintTarget, DatabaseDrop, DependencyClosure, DropBehavior,
    InlineIndex, RoleOptions, TableChange, TableDefinition, TableEdit,
};
mod relation;
mod view;
pub use catalog_types::Oid;
pub use relation::{Index, IndexDescriptor, Relation, RelationDescriptor};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("catalog transaction failure: {0}")]
    Transaction(#[source] error::transaction::Failure),
    #[error("catalog storage failure: {0}")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("invalid catalog")]
    InvalidCatalog,
    #[error("catalog identifier space exhausted")]
    IdExhausted,
    #[error("schema already exists")]
    SchemaExists,
    #[error("type already exists")]
    TypeExists,
    #[error("invalid enum definition")]
    InvalidEnumDefinition,
    #[error("schema does not exist")]
    SchemaNotFound,
    #[error("permission denied for schema")]
    ProtectedSchema,
    #[error("cannot change privileges on a system catalog")]
    ProtectedCatalog,
    #[error("permission denied")]
    InsufficientPrivilege,
    #[error("role already exists")]
    DuplicateRole,
    #[error("role does not exist")]
    UndefinedRole,
    #[error("column does not exist")]
    AttributeNotFound,
    #[error("object does not exist")]
    UndefinedObject,
    #[error("dependent privileges exist")]
    DependentPrivileges,
    #[error("password hashing failed")]
    PasswordHash,
    #[error("view definition is not supported")]
    UnsupportedView,
    #[error("cannot alter type of a column used by a view or rule")]
    ColumnUsedByView,
    #[error("dependent objects still exist")]
    DependentObjects,
    #[error("database already exists")]
    DatabaseExists,
    #[error("database does not exist")]
    DatabaseNotFound,
    #[error("table already exists")]
    TableExists,
    #[error("index already exists")]
    IndexExists,
    #[error("index does not exist")]
    IndexNotFound,
    #[error("constraint does not exist")]
    ConstraintNotFound,
    #[error("multiple primary keys are not allowed")]
    MultiplePrimaryKeys,
    #[error("primary key column must be not null")]
    RequiredByPrimaryKey,
    #[error("constraint already exists")]
    ConstraintExists,
    #[error("relation has the wrong type")]
    WrongObjectType,
    #[error("constraint operation is not supported")]
    UnsupportedConstraint,
    #[error("table does not exist")]
    TableNotFound,
}
impl From<error::Error> for Error {
    fn from(error: error::Error) -> Self {
        Self::Storage(error.into_boxed())
    }
}
impl From<std::num::TryFromIntError> for Error {
    fn from(_: std::num::TryFromIntError) -> Self {
        Self::InvalidCatalog
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy)]
pub struct ClusterCatalog;

#[derive(Clone, Copy)]
pub struct DatabaseCatalog<'a> {
    cache: Option<&'a Cache>,
    db: DatabaseId,
}

pub const DEFAULT_DATABASE: &str = "test";

pub use catalog_types::change::TableName;

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err(Error::InvalidCatalog);
    }
    Ok(())
}

#[derive(Clone)]
pub struct Table {
    name: String,
    primary_name: Option<String>,
    pub oid: Oid,
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    schema: VersionedColumns,
    pub indexes: Vec<Index>,
}

pub use catalog_types::change::RelationVersion;

impl Table {
    pub fn version(&self) -> RelationVersion {
        RelationVersion {
            oid: self.oid,
            revision: self.revision,
        }
    }

    pub fn schema(&self) -> &VersionedColumns {
        &self.schema
    }
    pub fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.indexes.iter().map(|i| i.tablet))
    }
    fn next_revision(&self) -> Result<NonZeroU64> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }
    pub fn write_target(&self) -> storage_row::WriteTarget {
        storage_row::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

impl ClusterCatalog {
    #[cfg(any(test, feature = "catalog-test"))]
    pub fn database(&self, snapshot: &dyn View, name: &str) -> Result<DatabaseCatalog<'static>> {
        Ok(DatabaseCatalog {
            cache: None,
            db: self.shared(snapshot).database(name)?.db,
        })
    }
    pub(crate) fn shared<'s>(&self, snapshot: &'s dyn View) -> Reader<'s> {
        Reader {
            snapshot,
            db: GLOBAL,
            cache: None,
        }
    }
    pub fn database_exists(&self, snapshot: &dyn View, name: &str) -> Result<bool> {
        check_name(name)?;
        Ok(self
            .shared(snapshot)
            .lookup::<Database>(Oid(2671), name.as_bytes())?
            .is_some())
    }
}

/// Collect scoped lock keys once while resolving an implicit SELECT.
/// The snapshot takes ownership of the buffer if all locks are available.
#[derive(Default)]
pub struct StatementReads {
    keys: Vec<NonZeroU64>,
}

impl StatementReads {
    pub fn record(&mut self, catalog: DatabaseCatalog<'_>, oid: Oid) -> Result<()> {
        self.keys.push(catalog.db.relation_lock(oid)?);
        Ok(())
    }

    pub fn into_keys(self) -> Vec<NonZeroU64> {
        self.keys
    }
}

impl Connection {
    pub fn catalog(&self) -> DatabaseCatalog<'_> {
        DatabaseCatalog {
            cache: None,
            db: self.db,
        }
    }
}

impl<'a> DatabaseCatalog<'a> {
    pub fn database_oid(self) -> Oid {
        Oid(self.db.0)
    }

    /// Resolve DDL against the selected database, without the session read cache.
    pub fn for_ddl(database: Oid) -> Self {
        Self { db: DatabaseId(database.0), cache: None }
    }

    fn local<'s>(&self, snapshot: &'s dyn View) -> Reader<'s>
    where
        'a: 's,
    {
        Reader {
            db: self.db,
            snapshot,
            cache: None,
        }
    }

    pub fn lock_relation(
        &self,
        tx: &dyn Edit,
        oid: Oid,
        mode: catalog_storage::ObjectLockMode,
        nowait: bool,
    ) -> Result<()> {
        let object = catalog_storage::LockObject {
            kind: catalog_storage::ObjectLockKind::Table,
            id: self.db.relation_lock(oid)?,
        };
        Ok(tx.lock(object, mode, nowait)?)
    }

    pub fn find_table<'n>(
        &self,
        snapshot: &dyn View,
        name: impl Into<TableName<'n>>,
    ) -> Result<Option<Table>> {
        self.resolver(snapshot)
            .relation(name.into())?
            .map(|relation| relation.table())
            .transpose()
    }
}
