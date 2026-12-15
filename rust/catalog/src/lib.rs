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
use engine::{Snapshot, StorageEngine, TabletId};
use std::num::NonZeroU64;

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
pub use resolve::{Resolver, SearchPath, ResolvedRelation};
mod storage;
use records::*;
use storage::*;

pub use edit::{
    CatalogEdit, ClusterEdit, ConstraintTarget, DatabaseDrop, DependencyClosure, DropBehavior,
    InlineIndex, TableChange, TableDefinition, TableEdit,
};
mod relation;
mod view;
pub use catalog_types::Oid;
pub use relation::{Index, Relation};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("catalog transaction failure: {0}")]
    Transaction(#[source] engine::TransactionError),
    #[error("catalog tablet failure: {0}")]
    Tablet(#[source] engine::TabletError),
    #[error("catalog storage failure: {0}")]
    Storage(#[source] Box<engine::Error>),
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
impl From<engine::TabletError> for Error {
    fn from(e: engine::TabletError) -> Self {
        match e {
            engine::TabletError::Transaction(t) => Self::Transaction(t),
            e => Self::Tablet(e),
        }
    }
}
impl From<engine::Error> for Error {
    fn from(e: engine::Error) -> Self {
        match e {
            engine::Error::Transaction(t) => Self::Transaction(t),
            engine::Error::Tablet(t) => Self::from(t),
            e => Self::Storage(Box::new(e)),
        }
    }
}
impl From<engine::TransactionError> for Error {
    fn from(e: engine::TransactionError) -> Self {
        Self::Transaction(e)
    }
}
impl From<std::num::TryFromIntError> for Error {
    fn from(_: std::num::TryFromIntError) -> Self {
        Self::InvalidCatalog
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy)]
pub struct ClusterCatalog<'a> {
    engine: &'a StorageEngine,
}

#[derive(Clone, Copy)]
pub struct DatabaseCatalog<'a> {
    cache: Option<&'a Cache>,
    engine: &'a StorageEngine,
    db: DatabaseId,
}

pub const DEFAULT_DATABASE: &str = "test";

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub schema: &'a str,
    pub table: &'a str,
}
impl<'a> From<&'a str> for TableName<'a> {
    fn from(table: &'a str) -> Self {
        Self {
            schema: "public",
            table,
        }
    }
}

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

/// A plan may only use this version within the database that bound it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationVersion {
    pub oid: Oid,
    pub revision: NonZeroU64,
}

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
    pub fn write_target(&self) -> engine::WriteTarget {
        engine::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

impl<'a> ClusterCatalog<'a> {
    pub fn new(engine: &'a StorageEngine) -> Self {
        Self { engine }
    }
    #[cfg(any(test, feature = "catalog-test"))]
    pub fn database(&self, snapshot: &Snapshot, name: &str) -> Result<DatabaseCatalog<'a>> {
        Ok(DatabaseCatalog {
            cache: None,
            engine: self.engine,
            db: self.shared(snapshot).database(name)?.db,
        })
    }
    fn shared<'s>(&'s self, snapshot: &'s Snapshot) -> Reader<'s> {
        Reader {
            engine: self.engine,
            snapshot,
            db: GLOBAL,
            cache: None,
        }
    }
    pub fn database_exists(&self, snapshot: &Snapshot, name: &str) -> Result<bool> {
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

    pub fn try_acquire(self, snapshot: &Snapshot) -> Result<Option<engine::StatementLocks>> {
        Ok(snapshot.try_statement_locks(self.keys)?)
    }
}

impl Connection {
    pub fn catalog<'a>(&'a self, engine: &'a StorageEngine) -> DatabaseCatalog<'a> {
        DatabaseCatalog {
            cache: None,
            engine,
            db: self.db,
        }
    }
}

impl<'a> DatabaseCatalog<'a> {
    pub fn engine(self) -> &'a StorageEngine {
        self.engine
    }

    fn local<'s>(&self, snapshot: &'s Snapshot) -> Reader<'s>
    where
        'a: 's,
    {
        Reader {
            engine: self.engine,
            db: self.db,
            snapshot,
            cache: None,
        }
    }

    pub fn lock_relation(
        &self,
        tx: &engine::Transaction,
        oid: Oid,
        mode: engine::ObjectLockMode,
        nowait: bool,
    ) -> Result<()> {
        let object = engine::LockObject {
            kind: engine::ObjectLockKind::Table,
            id: self.db.relation_lock(oid)?,
        };
        Ok(self.engine.lock_object(tx, object, mode, nowait)?)
    }

    pub fn find_table<'n>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'n>>,
    ) -> Result<Option<Table>> {
        self.resolver(snapshot).relation(name.into())?
            .map(|relation| relation.table()).transpose()
    }
}
