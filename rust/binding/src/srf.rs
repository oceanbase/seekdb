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

use query::Expr;
use sql_error::{Diagnostic, SqlState};

pub enum Placement<'a> {
    Clause(&'a str),
    Conditional(&'a str),
    Argument(&'a str),
    From,
}

impl Placement<'_> {
    pub fn check(&self, expression: &Expr, offset: Option<usize>) -> error::Result<()> {
        if !expression.contains_set_returning_call() {
            return Ok(());
        }
        let message = match self {
            Self::Clause(label) | Self::Conditional(label) => {
                format!("set-returning functions are not allowed in {label}")
            }
            Self::Argument(label) => {
                format!("{label} function calls cannot contain set-returning function calls")
            }
            Self::From => "set-returning functions must appear at top level of FROM".to_owned(),
        };
        let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message);
        if matches!(self, Self::Conditional(_) | Self::Argument(_)) {
            report.hint = Some(
                "You might be able to move the set-returning function into a LATERAL FROM item."
                    .to_owned(),
            );
        }
        Err(crate::diagnostic::locate(report.into(), offset))
    }
}

pub fn check_record_shape(
    actual: &[(String, sql_types::SqlType)],
    expected: impl ExactSizeIterator<Item = sql_types::Oid>,
    label: impl Fn(sql_types::Oid) -> error::Result<String>,
) -> error::Result<()> {
    let mismatch = |detail: String| {
        let mut error = Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            "function return row and query-specified return row do not match",
        );
        error.detail = Some(detail);
        error
    };
    if actual.len() != expected.len() {
        return Err(mismatch(format!(
            "Returned row contains {} attribute{}, but query expects {}.",
            actual.len(),
            if actual.len() == 1 { "" } else { "s" },
            expected.len()
        ))
        .into());
    }
    for (i, ((_, source), target)) in actual.iter().zip(expected).enumerate() {
        if source.oid() != target {
            return Err(mismatch(format!(
                "Returned type {} at ordinal position {}, but query expects {}.",
                label(source.oid())?,
                i + 1,
                label(target)?
            ))
            .into());
        }
    }
    Ok(())
}
