// Copyright (c) 2025 OceanBase.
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
use engine_runtime::Error as Storage;
use pgwire::error::{ErrorInfo, PgWireError};
use scalar::{Error as Eval, ExecutionInterruption, TokenizeConfigError, TokenizeError};
use transaction::Error as Tx;

use crate::session::QueryError;

pub(super) fn error(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        message.into(),
    )))
}

pub(super) fn worker_error(error: impl std::fmt::Display) -> PgWireError {
    eprintln!("PostgreSQL SQL worker: {error}");
    self::error("XX000", "SQL worker failed")
}

pub(super) fn query_error(query: QueryError) -> PgWireError {
    let (code, message) = match query {
        QueryError::Syntax => ("42601", "invalid SQL"),
        QueryError::ChangedResultType => ("0A000", "cached statement cannot change result type"),
        QueryError::InvalidParameters => ("08P01", "incorrect statement parameters"),
        QueryError::FailedTransaction => ("25P02", "current transaction is aborted"),
        QueryError::TooManyParameters => ("54000", "too many statement parameters"),
        QueryError::TooManyIndexColumns => ("54000", "too many index columns"),
        QueryError::Unsupported => ("0A000", "SQL feature is not supported"),
        QueryError::UnknownTable => ("42P01", "table does not exist"),
        QueryError::InvalidView => ("42P16", "view definition is no longer valid"),
        QueryError::UnknownVariable => ("42704", "unknown configuration parameter"),
        QueryError::RowTooLarge => ("54000", "row exceeds the storage size limit"),
        QueryError::InvalidRow => ("22000", "invalid row value"),
        QueryError::NoPartition => ("23514", "no partition accepts the row"),
        QueryError::ActiveTransaction => ("25001", "transaction is in progress"),
        QueryError::Storage(ref failure) => match **failure {
            Storage::IndexExists => ("42P07", "index already exists"),
            Storage::TooManyIndexes => ("54000", "too many indexes on table"),
            Storage::IndexNotFound => ("42704", "index does not exist"),
            Storage::IndexBuildCancelled => ("57014", "index build canceled"),
            Storage::TableExists => ("42P07", "table already exists"),
            Storage::TableNotFound => ("42P01", "table does not exist"),
            Storage::DatabaseExists => ("42P04", "database already exists"),
            Storage::DatabaseNotFound => ("3D000", "database does not exist"),
            _ => return worker_error(format_args!("{failure:?}")),
        },
        QueryError::Transaction(Tx::InvalidSavepoint) => ("3B001", "savepoint does not exist"),
        QueryError::Transaction(Tx::ReadOnly) => ("25006", "transaction is read only"),
        QueryError::Transaction(Tx::DuplicateKey { .. }) => ("23505", "duplicate key"),
        QueryError::Transaction(Tx::TimedOut) => ("57014", "transaction timeout"),
        QueryError::Transaction(Tx::Conflict) | QueryError::RowConflict(_) => {
            ("55P03", "row lock conflict")
        }
        QueryError::Transaction(Tx::StaleSchema | Tx::StaleWrite) => {
            ("40001", "transaction snapshot was invalidated")
        }
        QueryError::Transaction(Tx::Deadlock) => ("40P01", "deadlock detected"),
        QueryError::Evaluation(Eval::Interrupted(ExecutionInterruption::TransactionTimedOut)) => {
            ("57014", "transaction timeout")
        }
        QueryError::Evaluation(Eval::Interrupted(ExecutionInterruption::TimedOut)) => {
            ("57014", "statement timeout")
        }
        QueryError::Evaluation(Eval::Interrupted(_)) => ("57014", "query canceled"),
        QueryError::Evaluation(Eval::Tokenize(failure)) => return tokenize_error(failure),
        QueryError::Evaluation(Eval::DivisionByZero) => ("22012", "division by zero"),
        QueryError::Evaluation(
            Eval::Overflow { .. }
            | Eval::UnsignedOverflow { .. }
            | Eval::NegationOverflow
            | Eval::NumericFunctionOverflow
            | Eval::FloatingOverflow { .. }
            | Eval::SignedSubtractOverflow { .. }
            | Eval::MixedIntegerOverflow { .. },
        ) => ("22003", "numeric value out of range"),
        QueryError::Configuration(failure) => return error("22023", failure.to_string()),
        QueryError::Output(failure) => {
            return PgWireError::IoError(std::io::Error::new(failure.kind(), failure))
        }
        QueryError::Tablet(failure) => return worker_error(format_args!("{failure:?}")),
        failure => return worker_error(format_args!("{failure:?}")),
    };
    error(code, message)
}

fn tokenize_error(failure: TokenizeError) -> PgWireError {
    let (code, message) = match failure {
        TokenizeError::ArgumentCount => ("22023", "TOKENIZE expects one to three arguments"),
        TokenizeError::InvalidArgument => ("22023", "invalid TOKENIZE argument"),
        TokenizeError::UnknownParser => ("42704", "unknown full-text parser"),
        TokenizeError::InvalidEncoding => ("22021", "invalid UTF-8 input to TOKENIZE"),
        TokenizeError::UnsupportedCharset => ("0A000", "unsupported TOKENIZE input character set"),
        TokenizeError::InvalidJson => ("22032", "invalid TOKENIZE JSON options"),
        TokenizeError::JsonDepth => ("54001", "TOKENIZE JSON options are nested too deeply"),
        TokenizeError::OptionsArray => ("22023", "TOKENIZE options must be an array of objects"),
        TokenizeError::UnknownOption => ("22023", "unknown TOKENIZE option"),
        TokenizeError::OutputMode => ("22023", "TOKENIZE output must be default or all"),
        TokenizeError::Case => ("0A000", "TOKENIZE does not support the case option"),
        TokenizeError::Stopwords => ("0A000", "TOKENIZE does not support the stopwords option"),
        TokenizeError::ParserArguments => (
            "22023",
            "TOKENIZE additional_args must be an array of single-property objects",
        ),
        TokenizeError::UnsupportedParserOptions(parser) => {
            return error("0A000", format!("unsupported {} parser options", parser.name()));
        }
        TokenizeError::ParserConfig(config) => ("22023", match config {
            TokenizeConfigError::MinTokenSize => "min_token_size must be between 1 and 16",
            TokenizeConfigError::MaxTokenSize => "max_token_size must be between 10 and 84",
            TokenizeConfigError::TokenSizeRange => "max_token_size must be at least min_token_size",
            TokenizeConfigError::MinNgramSize => "min_ngram_size must be between 1 and 16",
            TokenizeConfigError::MaxNgramSize => "max_ngram_size must be between 1 and 16",
            TokenizeConfigError::NgramSizeRange => "max_ngram_size must be at least min_ngram_size",
            _ => "invalid TOKENIZE parser properties",
        }),
        TokenizeError::Allocation => ("53200", "TOKENIZE allocation failed"),
        TokenizeError::JsonConstruction => ("XX000", "could not build TOKENIZE result"),
    };
    error(code, message)
}
