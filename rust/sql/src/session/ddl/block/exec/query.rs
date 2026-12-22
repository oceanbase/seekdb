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

use super::super::{compile::Query, ReadPurpose};
use super::{
    annotate, sql_context, Access, Bindings, Execution, Parameters, Run, ScalarValue, Scope,
};
use crate::session::ReadPlan;
use sql_error::{Diagnostic, SqlState};
use std::borrow::Cow;

pub(in crate::session::ddl::block) fn validate_cursor_write(
    access: &Access<'_>,
    write: crate::WriteSource<'_>,
    mode: Parameters<'_>,
    parsed: &crate::ParsedStatement<'_>,
) -> error::Result<()> {
    crate::session::write::WritePlan::compile(access, write, mode).map_err(|error| {
        annotate(parsed.locate(error), |report| {
            if report.state != SqlState::UNDEFINED_TABLE || report.position.is_some() {
                return;
            }
            if let Some(target) = binding::write_target(write.node) {
                let table = target.source;
                let start = table.schema.unwrap_or(table.name).span().start;
                report.position = write
                    .source
                    .get(..start)
                    .map(|prefix| String::from_utf8_lossy(prefix).chars().count() + 1);
            }
        })
    })?;
    Ok(())
}

pub(super) struct Prepared<'q> {
    pub source: Cow<'q, [u8]>,
    pub start: usize,
    pub plan: ReadPlan,
    pub parameters: Vec<ScalarValue>,
}

impl Execution<'_, '_> {
    pub(super) fn prepare_cursor_query<'q>(
        &mut self,
        access: &Access<'_>,
        query: &'q Query,
        scope: Scope,
        run: Run<'_>,
        locator: Option<&mut Option<catalog::RelationVersion>>,
    ) -> error::Result<Prepared<'q>> {
        let (source, bindings) = match query {
            Query::Static(sql) => (
                Cow::Borrowed(sql.as_slice()),
                Bindings::Locals(&self.frame, scope),
            ),
            Query::Dynamic { query, using } => {
                let (sql, args) = self.dynamic_query(query, using, scope, run)?;
                (Cow::Owned(sql.into_bytes()), Bindings::Using(args))
            }
        };
        let command = if matches!(query, Query::Dynamic { .. }) {
            match parser::block_query_command(
                &source,
                crate::statement::postgres_mode(self.session.compile_settings()),
                super::super::stack_bounds(),
            ) {
                Ok(Some(command)) => Some(command),
                Ok(None) => {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_CURSOR_DEFINITION,
                        "cannot open multi-query plan as cursor",
                    )
                    .into())
                }
                Err(parser::ParseErrorKind::StackLimit) => {
                    return Err(Diagnostic::error(
                        SqlState::STATEMENT_TOO_COMPLEX,
                        "stack depth limit exceeded",
                    )
                    .into())
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let (input, start) = command.map_or((source.as_ref(), 0), |(span, _)| {
            (&source[span.start..span.end], span.start)
        });
        let Some((plan, _, parameters)) = self
            .session
            .prepare_block_read(access, input, bindings, ReadPurpose::Cursor(locator))
            .map_err(|error| sql_context(error, &source, start))?
        else {
            let (_, command) = command.ok_or_else(sql_error::unsupported)?;
            let tag = String::from_utf8_lossy(command).to_ascii_uppercase();
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_DEFINITION,
                format!("cannot open {tag} query as cursor"),
            )
            .into());
        };
        Ok(Prepared {
            source,
            start,
            plan,
            parameters,
        })
    }
}
