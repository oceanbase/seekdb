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

//! Compile queries against a caller-provided catalog and execute them over a row source.
//! Use [`crate::Session`] for transactional statement execution.

mod catalog;
mod ddl;
mod select;
mod settings;
mod temporal;
mod statement;
pub use settings::{CompileSettings, SqlMode, SqlModeError};
mod write;
mod transaction;
pub use transaction::{run_retryable_statement, run_statement, StatementAttempt, StatementHost};
pub use ddl::{RecordProjection, compile_partition_predicate, compile_index_expression, CheckConstraint, ColumnAttribute, CreateIndex, CreateTable, CreateTableElements, DdlStatement, HashPartition, InlineIndex};
pub use select::{prepare_select, QueryBatches, ReadCatalog, ReadTable, SelectColumn, SelectExplanation, CompiledQuery};
pub use statement::{BlockStep, parse_statement, ParsedStatement,
    PrepareError, QuerySource, SavepointCommand, RoleActivation, SessionCommand, SessionValue, StackBounds, Statement, StatementDeadline, StatementTime,
    SyntaxError, TableReference, TransactionCommand, VariableAssignment,
    VariableProjection, VariableValue, WriteSource};
pub use parser::{ShowWarnings, TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
pub use parser::query::ExplainFormat;
pub use parser::{
    ShowWarnings, TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope,
};

pub enum StatementError<E> {
    Syntax,
    Unsupported,
    InvalidArgument,
    CollationConflict(sql_types::TextCollation, sql_types::TextCollation),
    NoDatabase,
    UnknownColumn,
    DuplicateIndex,
    Catalog(E),
    Evaluation(scalar::Error),
}

impl<E> From<codegen::LoweringError> for StatementError<E> {
    fn from(error: codegen::LoweringError) -> Self {
        match error {
            codegen::LoweringError::Unsupported => Self::Unsupported,
            codegen::LoweringError::Evaluation(error) => Self::Evaluation(error),
        }
    }
}

impl<E> From<codegen::Unsupported> for StatementError<E> {
    fn from(_: codegen::Unsupported) -> Self {
        Self::Unsupported
    }
}

impl<E> From<binding::BindError<E>> for StatementError<E> {
    fn from(error: binding::BindError<E>) -> Self {
        Self::binding_error(error, Self::Catalog)
    }
}

impl<E> StatementError<E> {
    pub(crate) fn binding_error<C>(
        error: binding::BindError<C>,
        catalog: impl FnOnce(C) -> Self,
    ) -> Self {
        match error {
            binding::BindError::InvalidAnnArgument => Self::InvalidArgument,
            binding::BindError::CollationConflict(left, right) => {
                Self::CollationConflict(left, right)
            }
            binding::BindError::NoDatabase => Self::NoDatabase,
            binding::BindError::UnknownColumn(..) => Self::UnknownColumn,
            binding::BindError::Catalog(error) => catalog(error),
            _ => Self::Unsupported,
        }
    }
}
