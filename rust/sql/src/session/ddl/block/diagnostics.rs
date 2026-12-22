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

use super::{Datum, Oid};
use sql_error::{Diagnostic, SqlState};

impl super::Session {
    pub(in crate::session) fn unresolved_block_argument(name: &str, ty: Oid) -> error::Error {
        let mut report = Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("PL/pgSQL functions cannot accept type {}", ty.name()),
        );
        report.context = Some(format!(
            r#"compilation of PL/pgSQL function "{name}" near line 1"#
        ));
        report.into()
    }
}

pub(super) fn strict_detail(
    error: error::Error,
    names: &[(usize, String)],
    types: &[Option<sql_types::SqlType>],
    values: &[values::ScalarValue],
) -> error::Error {
    if names.is_empty() {
        return error;
    }
    let mut report = match error.downcast::<Diagnostic>() {
        Ok(report) => report,
        Err(error) => return error,
    };
    let mut fields = Vec::new();
    for (((order, name), ty), value) in names.iter().zip(types).zip(values) {
        let repr = if value.is_null() {
            "NULL".to_owned()
        } else if let Some(ty) = ty {
            let rendered = if ty.oid() == Oid::BOOL {
                scalar::diagnostic_value(value, Oid::BOOL)
            } else {
                scalar::postgres_text(value, ty.oid())
            };
            match rendered {
                Ok(v) => format!("'{}'", v.replace('\'', "''")),
                Err(_) => return report.into(),
            }
        } else {
            return report.into();
        };
        fields.push((*order, format!("{name} = {repr}")));
    }
    fields.sort_by_key(|(order, _)| *order);
    report.detail = Some(format!(
        "parameters: {}",
        fields
            .into_iter()
            .map(|(_, entry)| entry)
            .collect::<Vec<_>>()
            .join(", ")
    ));
    report.into()
}

pub(super) enum Condition {
    Others,
    State(SqlState),
}

impl Condition {
    pub fn matches(&self, actual: SqlState) -> bool {
        match self {
            Self::Others => !matches!(actual, SqlState::QUERY_CANCELED | SqlState::ASSERT_FAILURE),
            Self::State(expected) => {
                expected == &actual
                    || (expected.code().ends_with("000")
                        && actual.code()[..2] == expected.code()[..2])
            }
        }
    }
}

pub(super) fn conditions(
    out: &mut Vec<Condition>,
    value: &str,
    code: bool,
    offset: usize,
    name: &str,
    line: usize,
) -> error::Result<()> {
    if code {
        let state = SqlState::from_code(value).ok_or_else(|| {
            Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!(r#"invalid SQLSTATE code at or near "'{value}'""#),
            )
            .at_offset(offset)
        })?;
        out.push(Condition::State(state));
    } else if value == "others" {
        out.push(Condition::Others);
    } else {
        let before = out.len();
        out.extend(super::raise::condition_states(value).map(Condition::State));
        if out.len() == before {
            let mut report = Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(r#"unrecognized exception condition "{value}""#),
            );
            report.context = Some(format!(
                r#"compilation of PL/pgSQL function "{name}" near line {line}"#
            ));
            return Err(report.into());
        }
    }
    Ok(())
}

pub(super) enum Item {
    Rows,
    Routine,
    Context,
    State,
    Message,
    Detail,
    Hint,
    ErrorContext,
    Column,
    Constraint,
    Datatype,
    Table,
    Schema,
}

pub(super) fn text(value: &str) -> Datum {
    Datum::Scalar(Oid::TEXT, crate::session::system_view::text(value))
}

impl Item {
    pub(super) fn parse(kind: &str, stacked: bool, offset: usize) -> error::Result<Self> {
        let item = match kind {
            "row_count" => Self::Rows,
            "pg_routine_oid" => Self::Routine,
            "pg_context" => Self::Context,
            "returned_sqlstate" => Self::State,
            "message_text" => Self::Message,
            "pg_exception_detail" => Self::Detail,
            "pg_exception_hint" => Self::Hint,
            "pg_exception_context" => Self::ErrorContext,
            "column_name" => Self::Column,
            "constraint_name" => Self::Constraint,
            "pg_datatype_name" => Self::Datatype,
            "table_name" => Self::Table,
            "schema_name" => Self::Schema,
            _ => {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#"unrecognized GET DIAGNOSTICS item at or near "{kind}""#),
                )
                .at_offset(offset)
                .into())
            }
        };
        let allowed = match item {
            Self::Rows | Self::Routine => !stacked,
            Self::Context => true,
            _ => stacked,
        };
        if !allowed {
            let area = if stacked { "STACKED" } else { "CURRENT" };
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!(
                    "diagnostics item {} is not allowed in GET {area} DIAGNOSTICS",
                    kind.to_ascii_uppercase()
                ),
            )
            .at_offset(offset)
            .into());
        }
        Ok(item)
    }

    pub(super) fn field(&self, error: &Diagnostic) -> Datum {
        let value = match self {
            Self::State => return text(error.state.code()),
            Self::Message => return text(&error.message),
            Self::Detail => &error.detail,
            Self::Hint => &error.hint,
            Self::ErrorContext => &error.context,
            Self::Column => &error.column,
            Self::Constraint => &error.constraint,
            Self::Datatype => &error.datatype,
            Self::Table => &error.table,
            Self::Schema => &error.schema,
            Self::Rows | Self::Context | Self::Routine => unreachable!(),
        };
        text(value.as_deref().unwrap_or_default())
    }
}
