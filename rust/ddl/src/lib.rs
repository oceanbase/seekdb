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

//! Stage a single DDL command inside a caller-owned transaction.
//! Object handlers use the same savepoint, snapshot and storage lifecycle.

use catalog::{CatalogEdit, ClusterCatalog, ClusterEdit, DatabaseCatalog};
use catalog_storage::SchemaChange;
use catalog_types::native_table::VersionedColumns;
use storage_row::TabletId;

pub mod command;
pub mod host;
pub mod notices;
mod partition;
pub mod routine;
mod types;

mod database;
mod deletion;
mod drop_relation;
mod expressions;
mod extension;
mod index;
mod opclass;
mod privileges;
mod rewrite;
mod schema;
mod sequence;
mod statistics;
mod table;
mod temporary;
mod view;

pub use command::Command;
pub use table::truncate::reset_unlogged;
pub use temporary::{discard_temporary, discard_temporary_contents};
use catalog::DropBehavior;
use drop_relation::DropRelations;
use partition::storage::{PartitionKey, PartitionOptions};
use table::constraint::{CheckChange, GeneratedColumn, TableExpressions};
use table::layout::{append_column, retype_column, AttributeChange, ColumnAddition, ExpressionUse, Alteration, AlterMode, LockedTable};
use table::relation::CreateTable;

/// Session-local uses are invisible to the transaction's own lock requests.
pub trait RelationUse {
    fn is_active(&self, relation: catalog::Oid) -> bool;
    fn has_pending(&self, relation: catalog::Oid) -> bool;
}

pub struct Ddl<'a, S> {
    usage: Option<&'a dyn RelationUse>,
    notice: Option<&'a dyn Fn(String)>,
    calls: Option<Box<row_store::RowCall<'a>>>,
    storage: S,
    catalog: DatabaseCatalog<'a>,
    actor: catalog::Oid,
    path: catalog::SearchPath<'a>,
}

impl<'a, S: SchemaChange> Ddl<'a, S> {
    /// User commands must supply the effective role and path of this statement.
    pub fn in_transaction(
        catalog: DatabaseCatalog<'a>,
        storage: S,
        actor: catalog::Oid,
        path: catalog::SearchPath<'a>,
    ) -> Self {
        Self { storage, catalog, usage: None, notice: None, calls: None, actor, path }
    }

    // Only namespace cleanup and unlogged recovery run without a user statement.
    fn maintenance(catalog: DatabaseCatalog<'a>, storage: S) -> Self {
        Self::in_transaction(catalog, storage, catalog::Oid(10), catalog::SearchPath::new(&[], ""))
    }

    pub fn with_relation_use(mut self, usage: &'a dyn RelationUse) -> Self {
        self.usage = Some(usage);
        self
    }

    pub(crate) fn check_relation_use(
        &self,
        id: catalog::Oid,
        name: &str,
        operation: &'static str,
    ) -> error::Result<()> {
        self.check_inactive(id, name, operation)?;
        if self.usage.is_some_and(|usage| usage.has_pending(id)) {
            return Err(catalog::Error::PendingTriggers(operation, name.into()).into());
        }
        Ok(())
    }

    pub fn with_notice(mut self, notice: &'a dyn Fn(String)) -> Self {
        self.notice = Some(notice);
        self
    }

    /// Index builds and rewrites evaluate stored routines through the session.
    pub fn with_calls(mut self, calls: impl Fn(Option<&str>, sql_types::postgres::routines::SessionFunction, &[values::ScalarValue])
        -> error::Result<values::ScalarValue> + 'a) -> Self {
        self.calls = Some(Box::new(calls));
        self
    }

    /// Without an actor, each index expression runs as the table owner.
    pub(crate) fn row_context(&self) -> row_store::RowContext<'_> {
        row_store::RowContext { notice: self.notice, actor: None, calls: self.calls.as_deref() }
    }

    fn check_inactive(&self, id: catalog::Oid, name: &str, operation: &'static str) -> error::Result<()> {
        if self.usage.is_some_and(|usage| usage.is_active(id)) {
            return Err(catalog::Error::ActiveRelation(operation, name.into()).into());
        }
        Ok(())
    }

    fn execute_cluster<T>(
        &self,
        stage: impl FnOnce(ClusterEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(|| {
            let snapshot = self.storage.view()?;
            stage(ClusterCatalog.edit(&self.storage, snapshot.as_ref()))
        })
    }

    // Ownership and ACL edits lock the objects they change and pin
    // new role dependencies by OID. Never wait for them under the role barrier.
    fn execute_with_role_dependencies<T>(
        &self, stage: impl FnOnce(catalog::CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(|| {
            let snapshot = self.storage.view()?;
            stage(self.catalog_edit(snapshot.as_ref())?)
        })
    }

    /// Keep each operation atomic for callers that handle individual errors.
    /// The session owns the enclosing SQL statement and its retry boundary.
    fn execute<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(|| self.with_catalog(stage))
    }

    /// Read the transaction's current catalog without acquiring mutation privileges.
    /// Only names borrowed from syntax or the search path can escape the snapshot.
    fn resolve<T>(&self, read: impl FnOnce(catalog::Resolver<'_, 'a>) -> error::Result<T>) -> error::Result<T> {
        let snapshot = self.storage.view()?;
        read(self.catalog.resolver(snapshot.as_ref()).with_search_path(self.path))
    }

    fn lookup_name<'n>(&'n self, source: parser::TableReference<'n>) -> error::Result<catalog::TableName<'n>> {
        let name = binding::declaration::table_name(source)?;
        self.resolve(|resolver| {
            resolver.relation(name)?.map(|r| r.name()).ok_or_else(|| catalog::Error::TableNotFound.into())
        })
    }

    fn with_catalog<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let snapshot = self.catalog_snapshot()?;
        stage(self.catalog_edit(snapshot.as_ref())?)
    }

    fn catalog_snapshot(&self) -> error::Result<Box<dyn catalog_storage::View>> {
        // Even a superuser can create objects with default grants to
        // removable roles. Pin the grant sources before taking the snapshot.
        self.catalog.pin_roles(&self.storage)?;
        self.storage.view()
    }

    fn catalog_edit<'s>(&'s self, snapshot: &'s dyn catalog_storage::View) -> error::Result<CatalogEdit<'s>> {
        Ok(self.catalog.edit(&self.storage, snapshot).with_search_path(self.path).as_role(self.actor)?)
    }

    /// Root order matches the catalog definition. The base table is first.
    fn stage_table_roots(
        &self,
        catalog: &CatalogEdit<'_>,
        schema: &VersionedColumns,
        indexes: usize,
    ) -> error::Result<Vec<TabletId>> {
        let roots = catalog.new_tablets(1 + indexes)?;
        self.storage.stage_roots(&roots)?;
        self.stage_layout(roots[0], schema)?;
        Ok(roots)
    }

    fn stage_layout(&self, tablet: TabletId, schema: &VersionedColumns) -> error::Result<()> {
        let layout = row_store::RowCodec::physical_layout(schema)?;
        self.storage.stage_layout(tablet, Some(&layout))
    }

    fn retire(&self, tablets: &[TabletId]) -> error::Result<()> {
        self.storage.retire(tablets)?;
        for &tablet in tablets {
            self.storage.stage_layout(tablet, None)?;
        }
        Ok(())
    }
}
