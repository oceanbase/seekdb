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

use crate::BindError;
use sql_error::{Diagnostic, SqlState};

// The binder may recover from a lookup failure while resolving nested
// scopes. Only failures that escape binding become client diagnostics.
impl<C: Into<error::Error>> From<BindError<C>> for error::Error {
    fn from(error: BindError<C>) -> Self {
        use BindError::*;
        let (state, message) = match error {
            Catalog(error) => return error.into(),
            UnknownColumn(name, _) => return sql_error::undefined_column(&name),
            AmbiguousColumn(name, _) => {
                return Diagnostic::error(
                    SqlState::AMBIGUOUS_COLUMN,
                    format!(
                        "column reference \"{}\" is ambiguous",
                        String::from_utf8_lossy(&name)
                    ),
                )
                .into()
            }
            MissingTable { name, .. } | UnknownStarTable(name) => {
                return Diagnostic::error(
                    SqlState::UNDEFINED_TABLE,
                    format!(
                        "relation \"{}\" does not exist",
                        String::from_utf8_lossy(&name)
                    ),
                )
                .into()
            }
            DuplicateWriteColumn(name) | DuplicateDerivedColumn(name) => {
                return Diagnostic::error(
                    SqlState::DUPLICATE_COLUMN,
                    format!(
                        "column \"{}\" specified more than once",
                        String::from_utf8_lossy(&name)
                    ),
                )
                .into()
            }
            InsertColumnCount {
                targets,
                expressions,
            } => (
                SqlState::SYNTAX_ERROR,
                if targets > expressions {
                    "INSERT has more target columns than expressions"
                } else {
                    "INSERT has more expressions than target columns"
                },
            ),
            DuplicateTable(name) => {
                return Diagnostic::error(
                    SqlState::DUPLICATE_ALIAS,
                    format!(
                        "table name \"{}\" specified more than once",
                        String::from_utf8_lossy(&name)
                    ),
                )
                .into()
            }
            InvalidAnnArgument => (SqlState::INVALID_PARAMETER_VALUE, "invalid argument"),
            CollationConflict(..) => (SqlState::COLLATION_MISMATCH, "collation mismatch"),
            NoDatabase => (SqlState::INVALID_CATALOG_NAME, "no database selected"),
            ValuesTargetColumnCount(_) | EmptyValuesRow | TooManyValuesColumns => (
                SqlState::SYNTAX_ERROR,
                "VALUES row has the wrong number of columns",
            ),
            SetColumnCount
            | DerivedColumnCount
            | CommonTableColumnCount
            | SubqueryColumnCount(_) => (
                SqlState::SYNTAX_ERROR,
                "query has the wrong number of columns",
            ),
            GeneratedValuesTarget { .. } => (
                SqlState::GENERATED_ALWAYS,
                "cannot insert a non-DEFAULT value into a generated column",
            ),
            RecursiveCteRequiresUnion
            | RecursiveCteRequiresAnchor
            | RecursiveCteMultipleBranches
            | RecursiveCteOneReference
            | RecursiveCteNestedReference
            | RecursiveCteDistinct
            | RecursiveCteInvalidBranch
            | RecursiveCteJoin => (SqlState::INVALID_RECURSION, "invalid recursive query"),
            InvalidAggregate | InvalidGroupKey(_) | NestedGroupRow => (
                SqlState::GROUPING_ERROR,
                "invalid use of aggregate or grouping expression",
            ),
            Window(_) => (SqlState::WINDOWING_ERROR, "invalid window specification"),
            TemporalConversion(_) => (SqlState::INVALID_DATETIME_FORMAT, "invalid date or time"),
            MissingParameter => return sql_error::invalid_parameters(),
            InappropriateInto | DistinctNotAllowed | DuplicateStar | QualifiedUsingColumn
            | SelectOptions(_) => (SqlState::SYNTAX_ERROR, "invalid SQL"),
            InvalidSourceSpan => (SqlState::INTERNAL_ERROR, "internal error"),
            InvalidView { .. }
            | RecursiveView { .. }
            | ViewVariable
            | JsonValueDefaultNull
            | UndeclaredIntoVariable(_)
            | UnsupportedPreparedIntoVariable
            | ViewInto
            | SafeUpdatesRequiresFilter
            | UnknownDeleteTarget(_)
            | NonUpdatableUpdateTarget(_)
            | NonUpdatableDeleteTarget(_)
            | SetOrderTable(_)
            | NoTablesUsed
            | UnsupportedNaturalJoinSource
            | DuplicateLambdaParameter
            | LambdaArgumentCount
            | MapArgumentCount
            | UnnestColumnCount => return sql_error::unsupported(),
        };
        Diagnostic::error(state, message).into()
    }
}
