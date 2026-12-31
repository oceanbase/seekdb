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

use pgwire::api::{ClientInfo, ErrorHandler};
use pgwire::error::{ErrorInfo, PgWireError};
use sql_error::{Diagnostic, SqlState};

pub(super) struct ProtocolErrors;

impl ErrorHandler for ProtocolErrors {
    fn on_error<C: ClientInfo>(&self, _client: &C, error: &mut PgWireError) {
        // pgwire calls this hook before deciding whether to close the session.
        // UserError is also used by pgwire itself (e.g. invalid Bind messages).
        // pgwire groups missing statements and missing portals under 26000.
        if let PgWireError::PortalNotFound(name) = error {
            let mut diagnostic = Diagnostic::error(
                SqlState::INVALID_CURSOR_NAME,
                format!("portal \"{name}\" does not exist"),
            );
            *error = encode(&mut diagnostic);
            return;
        }
        if let PgWireError::ApiError(source) = error {
            if let Some(diagnostic) = source.downcast_mut::<Diagnostic>() {
                *error = encode(diagnostic);
                return;
            }
        }
        report(error.code(), error.severity(), None);
    }
}

fn report(sqlstate: &str, severity: &str, cause: Option<&str>) {
    // Message and detail can include SQL text, credentials, or row values.
    let condition = SqlState::condition(sqlstate).unwrap_or("UNKNOWN");
    if cause.is_some()
        || sqlstate == SqlState::INTERNAL_ERROR.code()
        || sqlstate == SqlState::STATEMENT_COMPLETION_UNKNOWN.code()
        || sqlstate == SqlState::DISK_FULL.code()
    {
        tracing::error!(sqlstate, condition, severity, cause, "SQL request failed");
    } else if severity == "FATAL"
        || sqlstate == SqlState::PROTOCOL_VIOLATION.code()
        || sqlstate == SqlState::DEADLOCK_DETECTED.code()
        || sqlstate == SqlState::OUT_OF_MEMORY.code()
    {
        tracing::warn!(sqlstate, condition, severity, "SQL request failed");
    } else {
        tracing::debug!(sqlstate, condition, severity, "SQL request failed");
    }
}

pub(super) fn diagnostic(diagnostic: Diagnostic) -> PgWireError {
    PgWireError::ApiError(Box::new(diagnostic))
}

fn encode(diagnostic: &mut Diagnostic) -> PgWireError {
    report(diagnostic.state.code(), diagnostic.severity.as_str(), diagnostic.log_detail());
    PgWireError::UserError(Box::new(take_info(diagnostic)))
}

pub(super) fn take_info(diagnostic: &mut Diagnostic) -> ErrorInfo {
    let severity = diagnostic.severity.as_str();
    let mut info = ErrorInfo::new(
        severity.into(),
        diagnostic.state.code().into(),
        std::mem::take(&mut diagnostic.message),
    );
    info.severity_nonlocalized = Some(severity.into());
    info.detail = diagnostic.detail.take();
    info.hint = diagnostic.hint.take();
    info.where_context = diagnostic.context.take();
    info.position = diagnostic.position.map(|offset| offset.to_string());
    if let Some(query) = diagnostic.internal_query.take() {
        info.internal_position = Some(query.position.to_string());
        info.internal_query = Some(query.sql);
    }
    info.schema = diagnostic.schema.take();
    info.table = diagnostic.table.take();
    info.column = diagnostic.column.take();
    info.datatype = diagnostic.datatype.take();
    info.constraint = diagnostic.constraint.take();
    info
}

/// Whether the error only says that the statement or its output was cut short.
pub(super) fn is_interruption(error: &PgWireError) -> bool {
    match error {
        PgWireError::IoError(_) => true,
        PgWireError::ApiError(source) => source.downcast_ref::<Diagnostic>()
            .is_some_and(|report| matches!(report.state, SqlState::QUERY_CANCELED | SqlState::ADMIN_SHUTDOWN)),
        _ => false,
    }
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
