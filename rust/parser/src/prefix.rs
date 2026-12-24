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

use crate::ast::{StatementSplits, TransactionCommand};
use crate::lex::{identifier, quoted_end, space};
use crate::{budget::Budget, grammar, ParseErrorKind, SqlMode, StackBounds};

pub fn single_command(
    source: &[u8],
    mode: crate::SqlMode,
    bounds: crate::StackBounds,
) -> Result<Option<(crate::Span, &[u8])>, crate::ParseErrorKind> {
    let parts = crate::split_sql(source, mode, false, bounds);
    if parts.failed {
        return Err(parts.error_kind);
    }
    let mut command = None;
    let mut start = 0;
    for end in parts.ends {
        let mut tokens = Tokens::new(&source[start..end], mode);
        let span = crate::Span { start, end };
        start = end;
        let Some(token) = tokens.next().map_err(|_| crate::ParseErrorKind::Syntax)? else {
            continue;
        };
        if !token.is(b";") && command.replace((span, token.text)).is_some() {
            return Ok(None);
        }
    }
    Ok(command)
}

pub fn transaction_command(sql: &[u8]) -> TransactionCommand {
    if sql.eq_ignore_ascii_case(b"begin") {
        TransactionCommand::Begin
    } else if sql.eq_ignore_ascii_case(b"commit") {
        TransactionCommand::Commit
    } else if sql.eq_ignore_ascii_case(b"rollback") {
        TransactionCommand::Rollback
    } else {
        TransactionCommand::None
    }
}

impl crate::Node {
    /// Transaction control without access mode or consistent snapshot options.
    pub fn simple_transaction_command(&self) -> TransactionCommand {
        use crate::NodeKind;

        match self.kind() {
            NodeKind::Begin if self.children.is_empty() && !self.is_start_transaction() => TransactionCommand::Begin,
            NodeKind::Commit | NodeKind::Rollback if self.value == 1 =>
                TransactionCommand::Chain { commit: self.kind() == NodeKind::Commit },
            NodeKind::PrepareTransaction => TransactionCommand::PrepareTransaction,
            NodeKind::Commit => TransactionCommand::Commit,
            NodeKind::Rollback => TransactionCommand::Rollback,
            _ => TransactionCommand::None,
        }
    }
}

pub(crate) struct Token<'a> {
    pub start: usize,
    pub end: usize,
    pub text: &'a [u8],
}

impl Token<'_> {
    pub fn is(&self, text: &[u8]) -> bool {
        self.text.eq_ignore_ascii_case(text)
    }
}

pub(crate) struct Tokens<'a> {
    sql: &'a [u8],
    pos: usize,
    mode: SqlMode,
}

impl<'a> Tokens<'a> {
    pub fn new(sql: &'a [u8], mode: SqlMode) -> Self {
        Self { sql, pos: 0, mode }
    }

    pub fn next(&mut self) -> Result<Option<Token<'a>>, ()> {
        while let Some(&byte) = self.sql.get(self.pos) {
            if space(byte) {
                self.pos += 1;
            } else if self.sql.get(self.pos..self.pos + 2) == Some(b"--")
            {
                while self.pos < self.sql.len() && self.sql[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else if self.sql.get(self.pos..self.pos + 2) == Some(b"/*") {
                let end = self.sql[self.pos + 2..]
                    .windows(2)
                    .position(|text| text == b"*/")
                    .ok_or(())?
                    + self.pos
                    + 4;
                self.pos = end;
            } else {
                break;
            }
        }
        let start = self.pos;
        let Some(&byte) = self.sql.get(start) else {
            return Ok(None);
        };
        self.pos = if let Some(token) =
            crate::lex::postgres::string(&self.sql[start..]).map_err(|_| ())?
        {
            start + token.len
        } else if matches!(byte, b'\'' | b'"') {
            let escaped = byte == b'\'' && !self.mode.no_backslash_escapes;
            quoted_end(self.sql, start, escaped).ok_or(())?
        } else if identifier(byte) {
            let mut end = start + 1;
            while self.sql.get(end).is_some_and(|byte| identifier(*byte)) {
                end += 1;
            }
            end
        } else {
            [
                b"<=>".as_slice(),
                b"->>",
                b">=",
                b"<=",
                b"<>",
                b"!=",
                b"<<",
                b">>",
                b":=",
                b"||",
                b"&&",
                b"->",
                b"::",
            ]
            .iter()
            .find(|operator| self.sql[start..].starts_with(operator))
            .map_or(start + 1, |operator| start + operator.len())
        };
        Ok(Some(Token {
            start,
            end: self.pos,
            text: &self.sql[start..self.pos],
        }))
    }
}

pub fn normalized_sql_length(sql: &[u8]) -> usize {
    let mut end = sql.len();
    while end > 0 && space(sql[end - 1]) {
        end -= 1;
    }
    if end > 0 && sql[end - 1] == 0 {
        end -= 1;
    }
    while end > 0 && space(sql[end - 1]) {
        end -= 1;
    }
    end
}

pub fn is_single_statement(input: &[u8]) -> bool {
    let mut end = input.len();
    while end > 0 && space(input[end - 1]) {
        end -= 1;
    }
    let sql = &input[..end];
    let mut semicolons = sql.iter().enumerate().filter(|(_, byte)| **byte == b';');
    match (semicolons.next(), semicolons.next()) {
        (None, _) => true,
        (Some((offset, _)), None) => offset + 1 == sql.len(),
        _ => false,
    }
}

pub fn split_sql(input: &[u8], mode: SqlMode, first_only: bool, bounds: StackBounds) -> StatementSplits {
    let budget = Budget::new(bounds);
    let stack_failure = || StatementSplits {
        ends: Vec::new(), failed: true, error_kind: ParseErrorKind::StackLimit,
    };
    if budget.checkpoint(0).is_err() { return stack_failure(); }
    let mut result = StatementSplits {
        ends: Vec::new(),
        failed: false,
        error_kind: ParseErrorKind::Syntax,
    };
    if is_single_statement(input) {
        result.ends.push(input.len());
        return result;
    }
    let mut end = normalized_sql_length(input);
    let mut last_semicolon = None;
    while end > 0 && (space(input[end - 1]) || input[end - 1] == b';') {
        end -= 1;
        if input[end] == b';' {
            last_semicolon = Some(end);
        }
    }
    end = last_semicolon.map_or(end, |semicolon| semicolon + 1);
    if end == 0 {
        result.ends.push(0);
        return result;
    }
    let input = &input[..end];
    let sql = &input[..end];
    let mut offset = 0;
    while offset < sql.len() {
        let diagnostics = crate::diagnostic::Diagnostics::default();
        let end = grammar::sql::statement_end(&sql[offset..], mode, false, &budget, &diagnostics)
            .ok().map(|length| offset + length);
        if budget.failure().is_some() { return stack_failure(); }
        match end {
            Some(end) if end > offset => {
                offset = end;
                result.ends.push(offset);
            }
            _ => {
                result.ends.push(sql.len());
                result.failed = true;
                break;
            }
        }
        if first_only {
            break;
        }
    }
    result
}
