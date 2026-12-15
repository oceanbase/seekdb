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

//! SQL sessions, planning and execution over the storage engine.

mod catalog;
mod ddl;
mod diagnostic;
mod point_read;

mod rows;
mod select;
mod session;
mod settings;
mod statement;
mod system_view;
mod temporal;
mod write;

#[derive(Clone)]
pub struct RowStore {
    engine: std::sync::Arc<engine::StorageEngine>,
    cache: std::sync::Arc<::catalog::Cache>,
    directory: std::sync::Arc<::catalog::Directory>,
    connection: Option<std::sync::Arc<::catalog::Connection>>,
    environment: session::environment::SessionEnvironment,
}
impl RowStore {
    pub fn open(
        directory: engine::StorageDirectory,
        metadata: engine::kv::Store,
    ) -> Result<Self, engine::Error> {
        Ok(Self {
            cache: Default::default(),
            engine: std::sync::Arc::new(engine::StorageEngine::open_rows(directory, metadata)?),
            directory: Default::default(),
            connection: None,
            environment: Default::default(),
        })
    }

    fn catalog(&self) -> error::Result<::catalog::DatabaseCatalog<'_>> {
        if let Some(connection) = &self.connection {
            return Ok(connection.catalog(self.engine()).with_cache(&self.cache));
        }
        #[cfg(test)]
        return Ok(::catalog::ClusterCatalog::new(self.engine()).database(&self.engine().snapshot(None)?, ::catalog::DEFAULT_DATABASE)?.with_cache(&self.cache));
        #[cfg(not(test))]
        Err(::catalog::Error::DatabaseNotFound.into())
    }

    pub fn engine(&self) -> &std::sync::Arc<engine::StorageEngine> {
        &self.engine
    }
}
pub use select::SelectColumn;
pub use diagnostic::{into_diagnostic, OutputError};
pub use session::{PreparedMetadata, Reply, Session};

use ddl::{ColumnChange, DdlStatement};
use parser::{TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
use point_read::PointRead;
use row_store::Error as RowStoreError;
type RowCursor<'a> = row_store::RowCursor<'a, engine::ScannedRows>;
use select::{prepare_select, CompiledQuery, ReadCatalog, ReadTable};
use settings::CompileSettings;
#[cfg(test)]
use statement::parse_statement;
use statement::{
    ParsedStatement, PrepareError, QuerySource, SavepointCommand, SessionCommand,
    SessionValue, StackBounds, Statement, TableReference, TransactionCommand,
    VariableAssignment, VariableProjection, VariableValue, WriteSource,
};
use write::{prepare_write, ColumnDefault, CompiledWrite, WriteColumn, WriteKind, WriteTable};

#[cfg(test)]
mod tests;
