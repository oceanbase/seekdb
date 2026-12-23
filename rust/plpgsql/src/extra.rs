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

use super::{Host, Program, SqlState};
use sql_error::{Diagnostic, Severity};

pub(super) fn level(
    setting: impl Fn(&str) -> Option<sql_spi::Setting>,
    check: &str,
) -> Option<Severity> {
    for (key, severity) in [
        ("plpgsql.extra_errors", Severity::Error),
        ("plpgsql.extra_warnings", Severity::Warning),
    ] {
        let Some(sql_spi::Setting::Text(list)) = setting(key) else {
            continue;
        };
        if list.eq_ignore_ascii_case("all")
            || list
                .split(',')
                .any(|item| item.trim().trim_matches('"').eq_ignore_ascii_case(check))
        {
            return Some(severity);
        }
    }
    None
}

pub(super) fn report(
    host: &dyn Host,
    mut error: Diagnostic,
    severity: Severity,
) -> error::Result<()> {
    if severity == Severity::Error {
        return Err(error.into());
    }
    error.severity = severity;
    error.context = Some(host.context());
    host.notice(error);
    Ok(())
}

impl Program {
    pub(crate) fn check_shadows(
        &self,
        setting: &dyn Fn(&str) -> Option<sql_spi::Setting>,
        notice: &mut dyn FnMut(Diagnostic),
        source: &[u8],
        span: sql_types::query::Span,
    ) -> error::Result<()> {
        let Some(severity) = level(setting, "shadowed_variables") else {
            return Ok(());
        };
        for (name, offset) in &self.namespace.shadows {
            let mut error = Diagnostic::new(
                severity,
                SqlState::DUPLICATE_ALIAS,
                format!(r#"variable "{name}" shadows a previously defined variable"#),
            );
            if severity == Severity::Error {
                return Err(super::locate_body(
                    error.at_offset(*offset).into(),
                    source,
                    span,
                ));
            }
            let padding = span.end.saturating_sub(span.start + source.len());
            let index = String::from_utf8_lossy(&source[..*offset]).chars().count() + 1;
            if padding > 0 && padding.is_multiple_of(2) {
                error.position = Some(span.start + padding / 2 + index);
            } else {
                error.internal_query = Some(Box::new(sql_error::InternalQuery { sql: String::from_utf8_lossy(source).into_owned(), position: index }));
            }
            notice(error);
        }
        Ok(())
    }
}

pub(super) fn assignment(severity: Severity) -> Diagnostic {
    let setting = if severity == Severity::Error {
        "extra_errors"
    } else {
        "extra_warnings"
    };
    let mut error = Diagnostic::new(
        severity,
        SqlState::DATATYPE_MISMATCH,
        "number of source and target fields in assignment does not match",
    );
    error.detail = Some(format!(
        "strict_multi_assignment check of {setting} is active."
    ));
    error.hint = Some("Make sure the query returns the exact list of columns.".into());
    error
}
