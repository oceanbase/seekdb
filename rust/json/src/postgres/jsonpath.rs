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

//! PostgreSQL JSONPath syntax shared by type input, GIN and execution.
mod lexer;
mod parser;
pub mod program;
mod render;
pub use parser::parse;
use program::Program;

#[derive(Debug)]
pub enum ParseError {
    Syntax(String),
    Numeric(String),
    Invalid,
    Escape(String),
    Null,
    HighSurrogate,
    LowSurrogate,
    Unterminated,
    Range,
    Depth,
    Last,
    Current,
    Flag(String),
    Expanded,
}

type Result<T> = std::result::Result<T, ParseError>;

pub fn normalize(input: &str) -> Result<String> {
    Program::read(&parse(input)?)
        .and_then(Program::text)
        .map_err(|_| ParseError::Depth)
}
