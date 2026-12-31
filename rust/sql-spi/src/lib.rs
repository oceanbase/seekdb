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

//! Contracts between a procedural language and the SQL session.
//! A plan belongs to one call. Opening a cursor transfers its execution
//! to the session. Neither the plan nor a cursor retains the caller's frame.
mod language;
mod record;
mod statement;
pub use record::RecordLayouts;
mod types;
pub use language::*;
pub use statement::*;
pub use types::*;

use error::{Error, Result};
use sql_error::Diagnostic;
use sql_types::Oid;
use values::ScalarValue;

pub trait Diagnostics {
    fn notice(&self, report: Diagnostic);
    /// Leave transaction failures and transport errors uncatchable.
    fn diagnostic(&self, error: Error) -> Result<Diagnostic>;
    fn location(&self, line: usize, statement: &'static str);
    fn context(&self) -> String;
}

/// Read one setting against the caller's current transaction snapshot.
pub enum Setting {
    Bool(bool),
    Text(std::borrow::Cow<'static, str>),
}

pub trait Host: Statements + Cursors + Diagnostics {
    /// Charge a nested operation to the same stack budget as routine calls.
    /// Invoke the callback once on success, restoring the budget on return.
    fn nested(&self, body: &mut dyn FnMut() -> Result<()>) -> Result<()>;
    fn types(&self) -> &dyn Types;
    fn check(&self) -> Result<()>;
    fn setting(&self, name: &str) -> Option<Setting>;
    fn assign_element(
        &self,
        array: &ScalarValue,
        ty: Oid,
        indices: Row,
        value: ScalarValue,
    ) -> Result<ScalarValue>;
    fn assign(&self, source: Oid, target: Oid, value: &ScalarValue) -> Result<Option<ScalarValue>>;
    fn check_domain(&self, domain: Oid, value: &ScalarValue) -> Result<()>;
    /// Invoke the body synchronously. Re-entrant calls use this same transaction.
    /// All rollback work completes before control returns to an exception handler.
    fn subtransaction(&self, body: &mut dyn FnMut() -> Result<()>) -> Result<()>;
    fn end_transaction(&self, commit: bool, chain: bool) -> Result<()>;
}

pub fn locate_body(error: error::Error, source: &[u8], span: sql_types::query::Span) -> error::Error {
    match error.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(located) => {
            let padding = span.end.saturating_sub(span.start + source.len());
            if padding > 0 && padding.is_multiple_of(2) {
                located
                    .diagnostic
                    .at_offset(span.start + padding / 2 + located.offset)
                    .into()
            } else {
                let mut report = located.diagnostic;
                let position = String::from_utf8_lossy(&source[..located.offset])
                    .chars()
                    .count()
                    + 1;
                report.internal_query =
                    Some(Box::new(sql_error::InternalQuery { sql: String::from_utf8_lossy(source).into_owned(), position }));
                report.into()
            }
        }
        Err(error) => error,
    }
}

/// A cursor can discover a stale tuple while binding a parameter or later,
/// when the executor expands it. Both errors belong to the PL/pgSQL caller.
pub fn cursor_datum_error(report: &Diagnostic) -> bool {
    report.state == sql_error::SqlState::DATUM_VERSION_MISMATCH
}

pub fn add_context(report: &mut Diagnostic, text: String) {
    if let Some(previous) = &mut report.context {
        previous.push('\n');
        previous.push_str(&text);
    } else {
        report.context = Some(text);
    }
}
