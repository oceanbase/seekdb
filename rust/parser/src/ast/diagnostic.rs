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

impl SqlMode {
    pub fn postgres() -> Self {
        Self { fold_identifiers: true, ansi_quotes: true, pipes_as_concat: true, ..Self::default() }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct SqlMode {
    pub fold_identifiers: bool,
    pub ansi_quotes: bool,
    pub no_backslash_escapes: bool,
    pub pipes_as_concat: bool,
    pub high_not_precedence: bool,
    pub real_as_float: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ParseDiagnostic {
    pub span: Span,
    pub expected: Vec<String>,
    pub detail: String,
}

pub struct StackBounds {
    pub low: usize,
    pub high: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParseMode {
    Sql,
    Routine,
    Trigger,
    Statistics,
    Expression,
    ExpressionList,
    RoutineDefinition,
    PlSql,
    PlExpression,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParseErrorKind {
    Syntax,
    StackLimit,
}
