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
use pgwire::error::{ErrorInfo, PgWireError};

use sql::QueryError;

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

pub(super) fn query_error(query: impl Into<QueryError>) -> PgWireError {
    match query.into() {
        QueryError::Diagnostic { code, message, detail, hint, position, context } => {
            let mut info = ErrorInfo::new("ERROR".into(), code.into(), message);
            info.detail = detail;
            info.hint = hint;
            info.position = position.map(|value| value.to_string());
            info.where_context = context;
            PgWireError::UserError(Box::new(info))
        }
        QueryError::Output(failure) => {
            PgWireError::IoError(std::io::Error::new(failure.kind(), failure))
        }
        QueryError::Internal(failure) => worker_error(failure),
    }
}
