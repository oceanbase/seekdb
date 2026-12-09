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

//! SQL statement planning and execution over caller-provided catalog and transaction access.

mod catalog;
mod ddl;
mod select;
mod statement;
#[cfg(feature = "cxx")]
mod text;
mod write;
mod transaction;
pub use transaction::{run_retryable_statement, run_statement, StatementAttempt, StatementHost};
pub use ddl::{CreateIndex, CreateTable, CreateTableElements, DdlStatement, InlineIndex};
pub use select::{prepare_select, ReadCatalog, ReadTable, SelectColumn, SelectExplanation, SelectPlan};
pub use statement::{parse_prepare, parse_text, parse_text_with_stack_bounds, ParsedStatement, PrepareStatement,
    PrepareError, QuerySource, SessionCommand, SessionValue, StackBounds, Statement,
    SavepointCommand, SyntaxError, TableReference, TextStatement, TransactionCommand, VariableAssignment,
    VariableProjection, VariableValue, WriteSource};
pub use parser::{ShowWarnings, TransactionAccess, TransactionIsolation, TransactionSetting, VariableScope};
pub use write::{prepare_write, ColumnDefault, MutationPlan, WriteColumn, WriteKind, WriteTable};

pub enum QueryError<E> {
    Syntax,
    Unsupported,
    InvalidArgument,
    UnknownColumn,
    DuplicateIndex,
    Catalog(E),
    Evaluation(scalar::Error),
}

impl<E> From<planner::ProgramError> for QueryError<E> {
    fn from(error: planner::ProgramError) -> Self {
        match error {
            planner::ProgramError::Unsupported => Self::Unsupported,
            planner::ProgramError::Evaluation(error) => Self::Evaluation(error),
        }
    }
}

impl<E> From<planner::Unsupported> for QueryError<E> {
    fn from(_: planner::Unsupported) -> Self {
        Self::Unsupported
    }
}

impl<E> From<binding::BindError<E>> for QueryError<E> {
    fn from(error: binding::BindError<E>) -> Self {
        match error {
            binding::BindError::InvalidAnnArgument => Self::InvalidArgument,
            binding::BindError::UnknownColumn(..) => Self::UnknownColumn,
            binding::BindError::Catalog(error) => Self::Catalog(error),
            _ => Self::Unsupported,
        }
    }
}

#[cfg(test)]
mod tests;
