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

//! SQL fragments embedded in an enclosing grammar. Prefixes consume only
//! their own input. All calls for one body share stack and diagnostic state.
use crate::{
    budget::Budget, diagnostic::Diagnostics, grammar::sql, Node, ParseErrorKind, ParseFailure,
    Span, SqlMode, StackBounds,
};
use peg::RuleResult;
use std::cell::Cell;

pub struct Identifier {
    pub text: String,
    pub start: usize,
}

pub struct Context {
    mode: SqlMode,
    budget: Budget,
    diagnostics: Diagnostics,
    furthest: Cell<usize>,
}

macro_rules! prefix {
    ($name:ident, $rule:ident, $result:ty) => {
        pub fn $name(&self, input: &[u8], offset: usize) -> RuleResult<$result> {
            self.prefix(sql::$rule(
                input,
                self.mode,
                true,
                &self.budget,
                &self.diagnostics,
                offset,
            ))
        }
    };
}

impl Context {
    pub fn new(mode: SqlMode, bounds: StackBounds) -> Self {
        Self {
            mode,
            budget: Budget::new(bounds),
            diagnostics: Diagnostics::default(),
            furthest: Cell::new(0),
        }
    }

    pub fn check_depth(&self, level: usize, max: usize, offset: usize) -> Result<(), &'static str> {
        self.budget.check_depth(level, max, offset)
    }

    pub fn failure(&self, input: &[u8], mut error: peg::error::ParseError<usize>) -> ParseFailure {
        if let Some(offset) = self.budget.failure() {
            return ParseFailure::at(
                ParseErrorKind::StackLimit,
                "stack depth limit exceeded",
                Span {
                    start: offset,
                    end: offset,
                },
            );
        }
        error.location = error.location.max(self.furthest.get());
        ParseFailure::syntax(input, self.mode, error, &self.diagnostics)
    }

    fn prefix<T>(
        &self,
        result: Result<(T, usize), peg::error::ParseError<usize>>,
    ) -> RuleResult<T> {
        match result {
            Ok((value, end)) => RuleResult::Matched(end, value),
            Err(error) => {
                self.furthest.set(self.furthest.get().max(error.location));
                RuleResult::Failed
            }
        }
    }

    prefix!(space, fragment_space, ());
    prefix!(ident, fragment_ident, Identifier);
    prefix!(qualified_ident, fragment_qualified_ident, Identifier);
    prefix!(type_alias, fragment_type_alias, String);
    prefix!(type_size, fragment_type_size, Span);
    prefix!(parameter, fragment_parameter, String);
    prefix!(string, fragment_string, StringLiteral);
    prefix!(query, fragment_query, ());

    pub fn expression(
        &self,
        input: &[u8],
        offset: usize,
        mode: ExpressionMode,
    ) -> RuleResult<Expression> {
        self.prefix(sql::fragment_expression(
            input,
            self.mode,
            true,
            &self.budget,
            &self.diagnostics,
            offset,
            mode,
        ))
    }

    /// Check one complete statement after the enclosing grammar removes its
    /// own clauses. Keep error locations relative to the original body.
    pub fn statement(&self, input: &[u8], origin: usize) -> Option<Statement> {
        // Backtracking from an exhausted PL block must not start a full
        // SQL parse before the next expression-level checkpoint.
        self.budget.checkpoint(origin).ok()?;
        let diagnostics = Diagnostics::default();
        match sql::fragment_statement(input, self.mode, true, &self.budget, &diagnostics) {
            Ok(kind) => Some(kind),
            Err(error) => {
                self.furthest
                    .set(self.furthest.get().max(origin + error.location));
                None
            }
        }
    }

    /// Quoted tokens and comments use the same lexer as SQL command splitting.
    pub fn tokens<'a>(&self, input: &'a [u8]) -> impl Iterator<Item = (Span, &'a [u8])> {
        let mut tokens = crate::prefix::Tokens::new(input, self.mode);
        std::iter::from_fn(move || {
            let token = tokens.next().ok()??;
            Some((
                Span {
                    start: token.start,
                    end: token.end,
                },
                token.text,
            ))
        })
    }
}

pub struct StringLiteral {
    pub bytes: Vec<u8>,
    pub span: Span,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExpressionMode {
    Scalar,
    WithSource,
}

pub enum Statement {
    Query,
    Returning,
    Command,
}

/// Syntactic facts needed by an enclosing grammar, independent of the SQL AST.
pub struct Expression {
    pub reference: Vec<String>,
    pub row: Option<Vec<(Span, bool)>>,
    pub unknown_literal: bool,
    pub subquery: bool,
}

impl Expression {
    pub(crate) fn describe(value: &Node, source: bool) -> Self {
        use crate::NodeKind as Kind;
        if source {
            return Self {
                reference: Vec::new(),
                row: None,
                unknown_literal: false,
                subquery: true,
            };
        }
        let text = |node: &Node| String::from_utf8_lossy(node.as_text()).into_owned();
        let reference = match value.column_path() {
            Some(parts) => parts.iter().map(text).collect(),
            None if value.kind() == Kind::Parameter => vec![text(value)],
            _ => Vec::new(),
        };
        let row = (value.kind() == Kind::ExprList).then(|| {
            crate::query::row_elements(value)
                .iter()
                .map(|field| {
                    let unknown = field.literal().is_some_and(|v| {
                        matches!(
                            v.kind,
                            crate::LiteralKind::String | crate::LiteralKind::Null
                        )
                    });
                    (field.span(), unknown)
                })
                .collect()
        });
        Self {
            reference,
            row,
            unknown_literal: matches!(value.unparenthesized().kind(), Kind::String | Kind::Null),
            subquery: value.contains_subquery(),
        }
    }
}
