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

use crate::{budget::Budget, grammar, ParseDiagnostic, ParseErrorKind, Span, SqlMode};
use std::cell::Cell;

#[derive(Default)]
pub(crate) struct Diagnostics {
    rule: Cell<Option<RuleFailure>>,
    lexical: Cell<Option<(ParseErrorKind, Span)>>,
}

#[derive(Clone, Copy)]
struct RuleFailure {
    offset: usize,
    span: Span,
    message: &'static str,
}

impl Diagnostics {
    pub(crate) fn clear(&self) {
        self.rule.take();
        self.lexical.take();
    }

    pub(crate) fn lexical(&self, kind: ParseErrorKind, span: Span) -> &'static str {
        if self.lexical.get().is_none_or(|(_, prev)| prev.start < span.start) {
            self.lexical.set(Some((kind, span)));
        }
        "invalid escape string"
    }

    // An invalid token must not become a different valid production when
    // PEG backtracks (for example a type name followed by a string).
    pub(crate) fn lexical_failure(&self) -> Option<ParseFailure> {
        self.lexical.get().map(|(kind, span)| ParseFailure::at(kind, "invalid escape string", span))
    }

    pub(crate) fn record(&self, message: &'static str, span: Span, offset: usize) -> &'static str {
        let failure = self.rule.get();
        if failure.as_ref().is_none_or(|previous| previous.offset < offset) {
            self.rule.set(Some(RuleFailure { offset, span, message }));
        }
        message
    }
}

#[derive(Debug)]
pub struct ParseFailure {
    pub kind: ParseErrorKind,
    pub message: String,
    pub diagnostic: ParseDiagnostic,
    pub expanded_sql: Vec<u8>,
}

impl ParseFailure {
    pub(crate) fn at(kind: ParseErrorKind, message: impl Into<String>, span: Span) -> Self {
        let message = message.into();
        Self {
            kind,
            message: message.clone(),
            diagnostic: ParseDiagnostic { span, expected: Vec::new(), detail: message },
            expanded_sql: Vec::new(),
        }
    }

    pub(crate) fn syntax(
        sql: &[u8],
        mode: SqlMode,
        error: peg::error::ParseError<usize>,
        diagnostics: &Diagnostics,
    ) -> Self {
        let (span, detail) = grammar::sql::diagnostic_token(
            sql, mode, false, &Budget::lexical_scan(), &Diagnostics::default(), error.location,
        ).expect("diagnostic tokenization accepts every byte");
        let mut diagnostic = ParseDiagnostic {
            span,
            expected: error.expected.tokens().map(str::to_owned).collect(),
            detail: detail.into(),
        };
        if let Some(failure) = diagnostics.rule.get().filter(|failure|
            failure.offset == error.location
                && error.expected.tokens().any(|expected| expected == failure.message)) {
            diagnostic.span = failure.span;
            diagnostic.detail = failure.message.into();
        }
        Self {
            kind: ParseErrorKind::Syntax,
            message: error.to_string(),
            diagnostic,
            expanded_sql: Vec::new(),
        }
    }

    pub(crate) fn remove_source_prefix(mut self, prefix: usize) -> Self {
        self.diagnostic.span.start = self.diagnostic.span.start.saturating_sub(prefix);
        self.diagnostic.span.end = self.diagnostic.span.end.saturating_sub(prefix);
        if prefix != 0 && !self.expanded_sql.is_empty() {
            self.expanded_sql.drain(..prefix);
        }
        self
    }
}

impl std::fmt::Display for ParseFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ParseFailure {}
