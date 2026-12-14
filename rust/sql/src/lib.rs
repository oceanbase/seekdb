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
mod error;
mod point_read;
mod row_store;
mod rows;
mod select;
mod session;
mod settings;
mod statement;
mod system_view;
mod settings_view;
mod postgres_catalog;
mod postgres_ddl;
mod relation_catalog;
pub mod unlogged;
mod temporal;
mod write;

pub use row_store::RowStore;
pub use select::SelectColumn;
pub use error::{OutputError, QueryError};
pub use session::{PreparedMetadata, Reply, Session};

use ddl::{ColumnChange, DdlStatement};
use parser::{TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
use point_read::PointRead;
use row_store::{Error as RowStoreError, Table};
use select::{prepare_select, CompiledQuery, ReadCatalog, ReadTable};
use settings::CompileSettings;
use statement::{
    parse_statement, ParsedStatement, PrepareError, QuerySource, SavepointCommand, SessionCommand,
    SessionValue, StackBounds, Statement, StatementError, TableReference, TransactionCommand,
    VariableAssignment, VariableProjection, VariableValue, WriteSource,
};
use write::{prepare_write, ColumnDefault, CompiledWrite, WriteColumn, WriteKind, WriteTable};

#[cfg(test)]
mod tests;
