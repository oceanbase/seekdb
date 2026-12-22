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
    prefix!(type_size, fragment_type_size, Node);
    prefix!(parameter, fragment_parameter, Node);
    prefix!(string, fragment_string, Node);
    prefix!(expression, fragment_expression, Node);
    prefix!(select, fragment_select, ());
    prefix!(select_statement, fragment_select_statement, ());
    prefix!(with_clause, fragment_with_clause, ());
    prefix!(targets, fragment_targets, ());
    prefix!(from_clause, fragment_from_clause, ());
    prefix!(read_tail, fragment_read_tail, ());
    prefix!(write, fragment_write, ());
    prefix!(returning, fragment_returning, ());
    prefix!(utility, fragment_utility, ());
}
