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

//! PostgreSQL SQL/JSON paths. Canonical output is also the stored text form.
use super::{containment::Item, Error};
use crate::path::ArrayIndex;
use crate::sql_path::{
    parse_postgres, ArraySelector, Comparison, Expression, FilterExpr as Predicate,
    FilterLiteral as Literal, ItemMethod, Operand, PathRoot, SqlPath, SqlPathStep as Step,
};

mod evaluate;

fn literal(value: &Literal) -> Result<String, Error> {
    Ok(match value {
        Literal::String(value) => serde_json::to_string(value)?,
        Literal::Number(number) => super::normalize(number)?,
        Literal::Boolean(value) => value.to_string(),
        Literal::Null => "null".into(),
    })
}

pub mod input;
mod lexer;

pub use input::{normalize_checked, InputError};

pub fn normalize(input: &str) -> Result<String, Error> {
    normalize_checked(input, |_, _| {}).map_err(|_| Error::Syntax)
}

pub use evaluate::{evaluate, EvaluationError};

/// Extract a necessary scalar equality for a lossy GIN probe. The document
/// is only used to build index keys. Neither opclass indexes array positions.
pub fn required_document(input: &str, exists: bool) -> Option<String> {
    let (_, expression) = parse_postgres(input.as_bytes()).ok()?;
    match expression {
        Expression::Path(path) => path_equality(&path, &[], None),
        // @? tests whether there is a result, including a false predicate.
        Expression::Predicate(_) if exists => None,
        Expression::Predicate(test) => equality(&test, &[]),
    }
}

fn equality(test: &Predicate, prefix: &[String]) -> Option<String> {
    match test {
        Predicate::And(a, b) => equality(a, prefix).or_else(|| equality(b, prefix)),
        Predicate::Exists(path, false) => path_equality(path, prefix, None),
        Predicate::Compare(Comparison::Equal, Operand::Path(path), Operand::Literal(value))
        | Predicate::Compare(Comparison::Equal, Operand::Literal(value), Operand::Path(path)) => {
            path_equality(path, prefix, Some(value))
        }
        _ => None,
    }
}

fn path_equality(path: &SqlPath, prefix: &[String], value: Option<&Literal>) -> Option<String> {
    let mut keys = match path.root() {
        PathRoot::Current => prefix.to_vec(),
        PathRoot::Root => Vec::new(),
    };
    for step in path.steps() {
        match step {
            Step::Member(key) => keys.push(key.clone()),
            Step::Array(_) | Step::ArrayWildcard => {}
            Step::Filter(test) => return equality(test, &keys),
            _ => return None,
        }
    }
    let mut doc = literal(value?).ok()?;
    for key in keys.iter().rev() {
        doc = format!("{{{}:{doc}}}", serde_json::to_string(key).ok()?);
    }
    Some(doc)
}
