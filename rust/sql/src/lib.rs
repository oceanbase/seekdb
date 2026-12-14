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
mod codegen;
pub mod compiler;
mod ddl;
mod logical_plan;
mod optimizer;
mod point_read;
mod rewrite;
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
pub use session::{PreparedMetadata, QueryError, Reply, Session};

use compiler::{
    parse_statement, prepare_select, prepare_write, ColumnChange, ColumnDefault, CompileSettings,
    CompiledQuery, CompiledWrite, DdlStatement, ParsedStatement, PrepareError, QuerySource,
    ReadCatalog, ReadTable, SavepointCommand, SessionCommand, SessionValue, StackBounds, Statement,
    StatementError, TableReference, TransactionAccess, TransactionCommand, TransactionIsolation,
    TransactionSetting, VariableAssignment, VariableProjection, VariableScope, VariableValue,
    WriteColumn, WriteKind, WriteSource, WriteTable,
};
use point_read::PointRead;
use row_store::{Error as RowStoreError, Table};

#[cfg(test)]
mod tests;
