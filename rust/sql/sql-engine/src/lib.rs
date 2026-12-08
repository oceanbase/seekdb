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
mod text;
mod write;
mod transaction;
pub use transaction::{run_statement, StatementHost};
pub use ddl::{CreateIndex, CreateTable, CreateTableElements, DdlStatement, InlineIndex};
pub use select::{prepare_select, ReadCatalog, ReadTable, SelectColumn, SelectExplanation, SelectPlan};
pub use statement::{parse_prepare, parse_text, ParsedPrepare, ParsedStatement, PointQuery,
    PrepareError, PreparedShape, QuerySource, SessionCommand, SessionValue, StackBounds, Statement,
    SyntaxError, TableReference, TextStatement, TransactionCommand, VariableAssignment,
    VariableProjection, VariableValue, WriteSource};
pub use parser::ShowWarnings;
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

/// Prepare the native single-key SELECT using the caller's authorized table layout.
pub fn prepare_point<T, M, E>(
    query: PointQuery<'_>,
    resolve: impl FnOnce(PointQuery<'_>) -> Result<(T, usize, row_data::ColumnDesc, M), QueryError<E>>,
) -> Result<(physical_plan::PreparedPoint<T>, M), QueryError<E>> {
    let (table, payload_slot, output, metadata) = resolve(query)?;
    let point = planner::prepare_point(table, payload_slot, output).map_err(|_| QueryError::Unsupported)?;
    Ok((point, metadata))
}
