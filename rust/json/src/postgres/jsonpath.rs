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
use program::{Access, Node, Op, Program};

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

/// GIN can only require equalities that must hold for a match. In particular
/// @? also matches a predicate returning false, and a disjunction needs a
/// candidate from either branch. Leave both to the heap recheck.
pub fn required_document(bytes: &[u8], exists: bool) -> Option<String> {
    let root = Program::read(bytes).ok()?.expr;
    // Only a chain with a filter can constrain the existence of a result.
    if exists && !matches!(root.read().ok()?, Op::Chain(..)) {
        return None;
    }
    extract(root, &[], None, 0)
}

fn extract<'a>(
    expr: Node<'a>,
    prefix: &[&'a str],
    literal: Option<&str>,
    depth: usize,
) -> Option<String> {
    if depth > 384 {
        return None;
    }
    let child = |node, literal| extract(node, prefix, literal, depth + 1);
    match expr.read().ok()? {
        Op::Binary("&&", left, right) => child(left, None).or_else(|| child(right, None)),
        Op::Unary("exists", path) => child(path, None),
        Op::Binary("==", a, b) => match (a.read().ok()?, b.read().ok()?) {
            (Op::Literal(value), _) => child(b, Some(value)),
            (_, Op::Literal(value)) => child(a, Some(value)),
            _ => None,
        },
        Op::Chain(base, mut steps) => {
            let mut keys = match base.read().ok()? {
                Op::Root => Vec::new(),
                Op::Current => prefix.to_vec(),
                _ => return None,
            };
            while let Some((step, tail)) = steps.split_first().ok()? {
                match step {
                    Access::Field(k) => keys.push(k),
                    Access::Elements | Access::Index(_) => {}
                    Access::Filter(predicate) => return extract(predicate, &keys, None, depth + 1),
                    _ => return None,
                }
                steps = tail;
            }
            document(&keys, literal?)
        }
        Op::Current => document(prefix, literal?),
        Op::Root => Some(literal?.into()),
        _ => None,
    }
}

fn document(keys: &[&str], value: &str) -> Option<String> {
    let mut result = String::new();
    for key in keys {
        result.push('{');
        super::quoted(key, &mut result).ok()?;
        result.push(':');
    }
    result.push_str(value);
    result.extend(std::iter::repeat_n('}', keys.len()));
    Some(result)
}
