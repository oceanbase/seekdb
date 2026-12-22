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

use super::super::compile::Query;
use super::{sql_context, Bindings, Execution, Scope};
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Plan, Purpose};
use std::borrow::Cow;

pub(super) struct Prepared<'q, 'a> {
    pub source: Cow<'q, [u8]>,
    pub start: usize,
    pub plan: Box<dyn Plan + 'a>,
}

impl<'a> Execution<'a> {
    pub(super) fn prepare_cursor_query<'q>(
        &mut self,
        query: &'q Query,
        scope: Scope,
        positioned: bool,
    ) -> error::Result<Prepared<'q, 'a>> {
        let (source, bindings) = match query {
            Query::Static(sql) => (
                Cow::Borrowed(sql.as_slice()),
                Bindings::Locals(&self.frame, scope),
            ),
            Query::Dynamic { query, using } => {
                let (sql, args) = self.dynamic_query(query, using, scope)?;
                (Cow::Owned(sql.into_bytes()), Bindings::Using(args))
            }
        };
        let command = if matches!(query, Query::Dynamic { .. }) {
            match parser::block_query_command(
                &source,
                self.host.sql_mode(),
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
        let Some(plan) = bindings
            .bind(self.host, |bind| {
                self.host
                    .prepare(input, bind, Purpose::Cursor { positioned }, false)
            })
            .map_err(|error| sql_context(self.host, error, &source, start))?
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
        })
    }
}
