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

mod columns;
mod composite;
pub use composite::CompositeChanges;
mod constraint;
mod foreign_key;
mod statistics;
mod like;
mod deletion;
mod domain;
mod routine;
mod cast;
mod opclass;
mod index;
mod namespace;
mod temporary;
mod index_backfill;
mod relation;
mod sequence;
mod partition;
mod rewrite;
mod view;

pub use catalog::DropBehavior;
pub use relation::CreateTable;
pub use columns::{ConstraintDrop, ExpressionUse, Alteration, AlterMode, LockedTable};
pub use constraint::{CheckChange, GeneratedColumn, TableExpressions};
pub use index::IndexKind;
pub use partition::{PartitionKey, PartitionOptions};

/// Only the transaction owner tracks deferred events and savepoint rollback.
pub trait PendingTriggers {
    fn has_pending(&self, relation: catalog::Oid) -> bool;
}

pub struct Ddl<'a, S> {
    pending: Option<&'a dyn PendingTriggers>,
    notice: Option<&'a dyn Fn(String)>,
    storage: S,
    catalog: DatabaseCatalog<'a>,
    actor: catalog::Oid,
    path: catalog::SearchPath<'a>,
    active: Option<catalog::Oid>,
}

impl<'a, S: SchemaChange> Ddl<'a, S> {
    pub fn in_transaction(catalog: DatabaseCatalog<'a>, storage: S) -> Self {
        Self {
            storage,
            catalog,
            active: None,
            pending: None,
            notice: None,
            actor: catalog::Oid(10),
            path: catalog::SearchPath::new(&[], ""),
        }
    }

    pub fn create_policy(
        &self, table: catalog::TableName<'_>, version: catalog::RelationVersion,
        name: &str, condition: query::Expr,
    ) -> error::Result<()> {
        self.execute(|edit| Ok(edit.create_policy(table, version, name, condition)?))
    }

    pub fn with_pending_triggers(mut self, pending: &'a dyn PendingTriggers) -> Self {
        self.pending = Some(pending);
        self
    }

    pub fn check_pending_triggers(
        &self,
        id: catalog::Oid,
        name: &str,
        operation: &'static str,
    ) -> error::Result<()> {
        if self.pending.is_some_and(|events| events.has_pending(id)) {
            return Err(catalog::Error::PendingTriggers(operation, name.into()).into());
        }
        Ok(())
    }

    pub fn with_notice(mut self, notice: &'a dyn Fn(String)) -> Self {
        self.notice = Some(notice);
        self
    }

    pub fn with_search_path(mut self, path: catalog::SearchPath<'a>) -> Self {
        self.path = path;
        self
    }

    pub fn as_role(mut self, actor: catalog::Oid) -> Self {
        self.actor = actor;
        self
    }

    pub fn within_statement(mut self, relation: catalog::Oid) -> Self {
        self.active = Some(relation);
        self
    }

    pub fn active_relation(&self) -> Option<catalog::Oid> {
        self.active
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    fn check_inactive(&self, id: catalog::Oid, name: &str, operation: &'static str) -> error::Result<()> {
        if self.active == Some(id) {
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

    /// Keep each operation atomic for callers that handle individual errors.
    /// The session owns the enclosing SQL statement and its retry boundary.
    fn execute<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(|| self.with_catalog(stage))
    }

    fn with_catalog<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        // Even a superuser can create objects with default grants to
        // removable roles. Pin the grant sources before taking the snapshot.
        self.catalog.pin_roles(&self.storage)?;
        let snapshot = self.storage.view()?;
        stage(self.catalog.edit(&self.storage, snapshot.as_ref()).with_search_path(self.path).as_role(self.actor)?)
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
