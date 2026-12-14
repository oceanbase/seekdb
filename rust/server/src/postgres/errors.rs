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

use pgwire::error::{ErrorInfo, PgWireError};
use sql_error::{Diagnostic, Severity, SqlState};

pub(super) fn diagnostic(diagnostic: Diagnostic) -> PgWireError {
    let severity = match diagnostic.severity {
        Severity::Error => "ERROR",
        Severity::Fatal => "FATAL",
    };
    tracing::warn!(sqlstate = diagnostic.state.code(), severity, "SQL request failed");
    let mut info = ErrorInfo::new(
        severity.into(),
        diagnostic.state.code().into(),
        diagnostic.message,
    );
    info.severity_nonlocalized = Some(severity.into());
    info.detail = diagnostic.detail;
    info.hint = diagnostic.hint;
    info.position = diagnostic.position.map(|offset| offset.to_string());
    info.schema = diagnostic.schema;
    info.table = diagnostic.table;
    info.column = diagnostic.column;
    info.datatype = diagnostic.datatype;
    info.constraint = diagnostic.constraint;
    PgWireError::UserError(Box::new(info))
}

pub(super) fn error(state: SqlState, message: impl Into<String>) -> PgWireError {
    diagnostic(Diagnostic::error(state, message))
}

pub(super) fn query_error(query: error::Error) -> PgWireError {
    match sql::into_diagnostic(query) {
        Ok(report) => diagnostic(report),
        Err(error) => PgWireError::IoError(error),
    }
}
