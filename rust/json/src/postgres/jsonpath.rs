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
pub mod program;
mod lexer;
mod parser;
mod render;
pub use parser::parse;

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

#[derive(Debug)]
pub struct Path {
    pub lax: bool,
    pub expr: Expr,
    pub needs_ids: bool,
}

#[derive(Debug)]
pub enum Expr {
    Root,
    Current,
    Last,
    Variable(String),
    // JSON spelling preserves exact numeric scale and quoted strings.
    Literal(String),
    Chain(Box<Expr>, Vec<Step>),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    Regex(Box<Expr>, String, String),
}

#[derive(Debug)]
pub enum Step {
    Field(String),
    Fields,
    Elements,
    Index(Vec<(Expr, Option<Expr>)>),
    Descend(u32, u32),
    Filter(Expr),
    Method(&'static str, Vec<String>),
}

impl Expr {
    pub fn predicate(&self) -> bool {
        matches!(
            self,
            Self::Binary(
                "&&" | "||" | "==" | "!=" | ">" | "<" | ">=" | "<=" | "starts with",
                ..
            ) | Self::Regex(..)
                | Self::Unary("!" | "exists" | "is unknown", _)
        )
    }
}

pub fn normalize(input: &str) -> Result<String> {
    parse(input).map(|p| p.to_string())
}

/// GIN can only require equalities that must hold for a match. In particular
/// @? also matches a predicate returning false, and a disjunction needs a
/// candidate from either branch. Leave both to the heap recheck.
pub fn required_document(input: &str, exists: bool) -> Option<String> {
    let path = parse(input).ok()?;
    if exists && path.expr.predicate() {
        return None;
    }
    extract(&path.expr, &[], None)
}

fn extract<'a>(expr: &'a Expr, prefix: &[&'a str], literal: Option<&str>) -> Option<String> {
    match expr {
        Expr::Binary("&&", left, right) => {
            extract(left, prefix, None).or_else(|| extract(right, prefix, None))
        }
        Expr::Unary("exists", path) => extract(path, prefix, None),
        Expr::Binary("==", a, b) => match (&**a, &**b) {
            (Expr::Literal(value), path) | (path, Expr::Literal(value)) => {
                extract(path, prefix, Some(value))
            }
            _ => None,
        },
        Expr::Chain(base, steps) => {
            let mut keys = match **base {
                Expr::Root => Vec::new(),
                Expr::Current => prefix.to_vec(),
                _ => return None,
            };
            for step in steps {
                match step {
                    Step::Field(k) => keys.push(k),
                    Step::Elements | Step::Index(_) => {}
                    Step::Filter(predicate) => return extract(predicate, &keys, None),
                    _ => return None,
                }
            }
            document(&keys, literal?)
        }
        Expr::Current => document(prefix, literal?),
        Expr::Root => Some(literal?.into()),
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
