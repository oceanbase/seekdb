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

fn method_name(method: ItemMethod) -> Result<&'static str, Error> {
    Ok(match method {
        ItemMethod::Double => "double",
        ItemMethod::Size => "size",
        ItemMethod::Type => "type",
        ItemMethod::Abs => "abs",
        ItemMethod::Floor => "floor",
        ItemMethod::Ceiling => "ceiling",
        _ => return Err(Error::Syntax),
    })
}

fn index_text(index: ArrayIndex) -> String {
    match (index.from_end, index.value) {
        (false, n) => n.to_string(),
        (true, 0) => "last".into(),
        (true, n) => format!("last - {n}"),
    }
}

fn path_text(path: &SqlPath, in_filter: bool) -> Result<String, Error> {
    let mut out = match path.root() {
        PathRoot::Root => "$".to_owned(),
        PathRoot::Current if in_filter => "@".to_owned(),
        PathRoot::Current => return Err(Error::Syntax),
    };
    for step in path.steps() {
        match step {
            Step::Member(key) => {
                out.push('.');
                super::quoted(key, &mut out)?;
            }
            Step::MemberWildcard => out.push_str(".*"),
            Step::Descendant => out.push_str(".**"),
            Step::ArrayWildcard => out.push_str("[*]"),
            Step::Array(selectors) => {
                out.push('[');
                for (i, selector) in selectors.iter().enumerate() {
                    if i != 0 {
                        out.push(',');
                    }
                    match *selector {
                        ArraySelector::Cell(index) => out.push_str(&index_text(index)),
                        ArraySelector::Range(lo, hi) => {
                            out.push_str(&format!("{} to {}", index_text(lo), index_text(hi)));
                        }
                    }
                }
                out.push(']');
            }
            Step::Method(method) => out.push_str(&format!(".{}()", method_name(*method)?)),
            Step::Filter(test) => out.push_str(&format!("?({})", predicate_text(test, true, 1)?)),
        }
    }
    Ok(out)
}

fn operand_text(op: &Operand, in_filter: bool) -> Result<String, Error> {
    match op {
        Operand::Path(path) => path_text(path, in_filter),
        Operand::Literal(value) => literal(value),
        Operand::Method(value, method) => {
            Ok(format!("{}.{}()", literal(value)?, method_name(*method)?))
        }
        Operand::Variable(name) => Ok(format!("${}", serde_json::to_string(name)?)),
    }
}

fn predicate_text(test: &Predicate, in_filter: bool, parent: u8) -> Result<String, Error> {
    let (level, text) = match test {
        Predicate::Or(left, right) | Predicate::And(left, right) => {
            let (level, op) = if matches!(test, Predicate::Or(..)) {
                (1, "||")
            } else {
                (2, "&&")
            };
            let left = predicate_text(left, in_filter, level)?;
            let right = predicate_text(right, in_filter, level)?;
            (level, format!("{left} {op} {right}"))
        }
        Predicate::Not(test) => (4, format!("!({})", predicate_text(test, in_filter, 1)?)),
        Predicate::Exists(path, negate) => {
            let expr = format!("exists ({})", path_text(path, in_filter)?);
            (4, if *negate { format!("!({expr})") } else { expr })
        }
        Predicate::Compare(op, left, right) => {
            let symbol = match op {
                Comparison::Equal => "==",
                Comparison::NotEqual => "!=",
                Comparison::Less => "<",
                Comparison::LessEqual => "<=",
                Comparison::Greater => ">",
                Comparison::GreaterEqual => ">=",
                Comparison::StartsWith => "starts with",
                _ => return Err(Error::Syntax),
            };
            let left = operand_text(left, in_filter)?;
            let right = operand_text(right, in_filter)?;
            (3, format!("{left} {symbol} {right}"))
        }
    };
    Ok(if level < parent {
        format!("({text})")
    } else {
        text
    })
}

pub fn normalize(input: &str) -> Result<String, Error> {
    let (lax, expression) = parse_postgres(input.as_bytes()).map_err(|_| Error::Syntax)?;
    let text = match expression {
        Expression::Path(path) => path_text(&path, false)?,
        Expression::Predicate(test) => predicate_text(&test, false, 4)?,
    };
    Ok(if lax { text } else { format!("strict {text}") })
}
pub use evaluate::{evaluate, query_array, EvaluationError};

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
