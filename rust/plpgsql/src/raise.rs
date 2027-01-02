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

mod conditions;

use super::compile::{Expression, Scope, Statement};

use super::{Datum, Execution};
use crate::syntax::{BlockExpr, RaiseField as Field, RaiseLevel, RaiseOption, RaiseSource};
use sql_types::query::Span;
use sql_error::{Diagnostic, Severity, SqlState};

pub(super) fn condition_states(name: &str) -> impl Iterator<Item = SqlState> + '_ {
    conditions::CONDITIONS
        .iter()
        .filter_map(move |&(label, state)| (label == name).then_some(state))
}

fn condition(name: &str) -> error::Result<SqlState> {
    condition_states(name).next().ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"unrecognized exception condition "{name}""#),
        )
        .into()
    })
}

enum Source {
    Format {
        parts: Vec<String>,
        arguments: Vec<Expression>,
    },
    Condition {
        state: SqlState,
        name: String,
    },
    Using,
}

pub(super) struct Raise {
    severity: Severity,
    source: Source,
    options: Vec<(Field, Expression)>,
}

impl Raise {
    pub(super) fn heap_bytes(&self) -> usize {
        let source = match &self.source {
            Source::Format { parts, arguments } => {
                parts.capacity() * size_of::<String>() + parts.iter().map(String::capacity).sum::<usize>()
                    + arguments.capacity() * size_of::<Expression>()
                    + arguments.iter().map(Expression::heap_bytes).sum::<usize>()
            }
            Source::Condition { name, .. } => name.capacity(),
            Source::Using => 0,
        };
        source + self.options.capacity() * size_of::<(Field, Expression)>()
            + self.options.iter().map(|(_, e)| e.heap_bytes()).sum::<usize>()
    }

    pub(super) fn compile(
        level: RaiseLevel,
        source: RaiseSource,
        options: Vec<RaiseOption>,
        body: &[u8],
        expression: impl Fn(BlockExpr) -> Expression,
    ) -> error::Result<Self> {
        let syntax = |span: Span, message: &str| {
            let token = String::from_utf8_lossy(&body[span.start..span.end]);
            Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                format!(r#"{message} at or near "{token}""#),
            )
            .at_offset(span.start)
        };
        let severity = match level {
            RaiseLevel::Exception => Severity::Error,
            RaiseLevel::Warning => Severity::Warning,
            RaiseLevel::Notice => Severity::Notice,
            RaiseLevel::Info => Severity::Info,
            RaiseLevel::Log => Severity::Log,
            RaiseLevel::Debug => Severity::Debug,
        };
        let source = match source {
            RaiseSource::Format { format, arguments } => Source::Format {
                parts: notice_parts(&format, arguments.len())?,
                arguments: arguments.into_iter().map(&expression).collect(),
            },
            RaiseSource::Condition(name) => Source::Condition {
                state: condition(&name)?,
                name,
            },
            RaiseSource::SqlState { code, span } => {
                let name = String::from_utf8(code)?;
                let state = SqlState::from_code(&name)
                    .ok_or_else(|| syntax(span, "invalid SQLSTATE code"))?;
                Source::Condition { state, name }
            }
            RaiseSource::Using => Source::Using,
        };
        Ok(Self {
            severity,
            source,
            options: options
                .into_iter()
                .map(|option| (option.field, expression(option.value)))
                .collect(),
        })
    }

    pub(super) fn stored_notice(
        &self,
        found: usize,
        namespace: &super::compile::Namespace,
        scope: Scope,
    ) -> Option<sql_types::postgres::routines::FunctionNotice> {
        if self.severity != Severity::Notice || !self.options.is_empty() {
            return None;
        }
        let Source::Format { parts, arguments } = &self.source else {
            return None;
        };
        use super::syntax::NoticeValue;
        use sql_types::postgres::NoticeArgument;
        let arguments = arguments
            .iter()
            .map(|expr| match expr.variable {
                Some((slot, None)) if slot < found => Some(NoticeArgument::Input(slot)),
                _ => match super::syntax::notice_value(&expr.sql)? {
                    NoticeValue::Setting(key) => Some(NoticeArgument::Setting(key)),
                    NoticeValue::Row(path) => {
                        let input = namespace.lookup(scope, path.label.as_deref(), &path.name)?;
                        (input < found).then(|| NoticeArgument::RowJson { input, fields: Vec::new() })
                    }
                },
            })
            .collect::<Option<_>>()?;
        Some(sql_types::postgres::routines::FunctionNotice {
            parts: parts.clone(),
            arguments,
        })
    }
}

fn duplicate(field: &str) -> error::Error {
    Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        format!("RAISE option already specified: {field}"),
    )
    .into()
}

impl Execution<'_> {
    pub(super) fn check_assertion(
        &mut self,
        condition: &Expression,
        message: Option<&Expression>,
        scope: Scope,
    ) -> error::Result<()> {
        if !matches!(
            self.host.setting("plpgsql.check_asserts"),
            Some(sql_spi::Setting::Bool(true))
        ) {
            return Ok(());
        }
        if self.evaluate_boolean(condition, scope)? {
            return Ok(());
        }
        let message = match message.map(|expr| self.evaluate(expr, scope)).transpose()? {
            None | Some(Datum::Null) => "assertion failed".into(),
            Some(value) => value.display(self.host.types())?,
        };
        Err(Diagnostic::error(SqlState::ASSERT_FAILURE, message).into())
    }

    pub(super) fn raise(&mut self, spec: &Raise, stmt: &Statement) -> error::Result<()> {
        let mut report = Diagnostic::new(spec.severity, SqlState::SUCCESSFUL_COMPLETION, "");
        let mut message = None;
        let mut condition_name = None;
        match &spec.source {
            Source::Format { parts, arguments } => {
                let mut text = parts[0].clone();
                for (argument, suffix) in arguments.iter().zip(&parts[1..]) {
                    let value = self.evaluate(argument, stmt.scope)?;
                    text.push_str(&value.display(self.host.types())?);
                    text.push_str(suffix);
                }
                message = Some(text);
            }
            Source::Condition { state, name } => {
                report.state = *state;
                condition_name = Some(name.clone());
            }
            Source::Using => (),
        }
        for (field, expr) in &spec.options {
            let value = self.evaluate(expr, stmt.scope)?;
            if matches!(value, Datum::Null) {
                return Err(Diagnostic::error(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "RAISE statement option cannot be null",
                )
                .into());
            }
            let text = value.display(self.host.types())?;
            let (target, label) = match field {
                Field::Errcode => {
                    if report.state != SqlState::SUCCESSFUL_COMPLETION {
                        return Err(duplicate("ERRCODE"));
                    }
                    report.state = match SqlState::from_code(&text) {
                        Some(state) => state,
                        None => condition(&text)?,
                    };
                    condition_name = Some(text);
                    continue;
                }
                Field::Message => (&mut message, "MESSAGE"),
                Field::Detail => (&mut report.detail, "DETAIL"),
                Field::Hint => (&mut report.hint, "HINT"),
                Field::Column => (&mut report.column, "COLUMN"),
                Field::Constraint => (&mut report.constraint, "CONSTRAINT"),
                Field::Datatype => (&mut report.datatype, "DATATYPE"),
                Field::Table => (&mut report.table, "TABLE"),
                Field::Schema => (&mut report.schema, "SCHEMA"),
            };
            if target.is_some() {
                return Err(duplicate(label));
            }
            *target = Some(text);
        }
        if report.state == SqlState::SUCCESSFUL_COMPLETION && spec.severity == Severity::Error {
            report.state = SqlState::RAISE_EXCEPTION;
        }
        report.message = message
            .or(condition_name)
            .unwrap_or_else(|| report.state.code().to_owned());
        if spec.severity == Severity::Error {
            return Err(report.into());
        }
        if report.state == SqlState::SUCCESSFUL_COMPLETION && spec.severity == Severity::Warning {
            report.state = SqlState::WARNING;
        }
        report.context = Some(self.host.context());
        self.host.notice(report);
        Ok(())
    }
}

fn notice_parts(format: &[u8], arguments: usize) -> error::Result<Vec<String>> {
    let mut chars = std::str::from_utf8(format)?.chars().peekable();
    let mut part = String::new();
    let mut parts = Vec::new();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next_if_eq(&'%').is_none() {
            parts.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    if parts.len() != arguments {
        let count = if parts.len() < arguments {
            "many"
        } else {
            "few"
        };
        return Err(Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            format!("too {count} parameters specified for RAISE"),
        )
        .into());
    }
    parts.push(part);
    Ok(parts)
}
