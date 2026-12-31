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

//! SQL/JSON path volatility depends on temporal comparisons, including
//! references to the current filter item and SQL PASSING variables.
use super::{parsed, Access, Node, Oid, Op, Program};
use crate::builtins::date_mask;

#[derive(Clone, Copy, PartialEq)]
enum Value {
    Other,
    Local,
    Zoned,
    UnknownZone,
}

impl Value {
    fn datetime(mask: Option<&&str>) -> Self {
        let Some(mask) = mask else {
            return Self::UnknownZone;
        };
        let upper = mask.to_ascii_uppercase();
        let mut rest = upper.as_str();
        while let Some(ch) = rest.chars().next() {
            if ch == '"' {
                let Some((_, tail)) = rest[1..].split_once('"') else {
                    break;
                };
                rest = tail;
            } else if let Some(field) = date_mask::token(rest) {
                if matches!(field, "TZH" | "TZM" | "TZ" | "OF") {
                    return Self::Zoned;
                }
                rest = &rest[field.len()..];
            } else {
                rest = &rest[ch.len_utf8()..];
            }
        }
        Self::Local
    }
}

// None means the path can depend on the session, or cannot be classified.
fn classify(
    node: Node<'_>,
    current: Value,
    variable: &dyn Fn(&str) -> Option<Oid>,
) -> Option<Value> {
    use Value::*;
    Some(match node.read().ok()? {
        Op::Current => current,
        Op::Variable(name) => match variable(name) {
            Some(Oid::TIME | Oid::DATE | Oid::TIMESTAMP) => Local,
            Some(Oid::TIME_WITH_TIME_ZONE | Oid::TIMESTAMPTZ) => Zoned,
            _ => Other,
        },
        Op::Chain(base, mut steps) => {
            let mut item = classify(base, current, variable)?;
            while let Some((step, tail)) = steps.split_first().ok()? {
                item = match step {
                    Access::Method(
                        "date" | "time" | "time_tz" | "timestamp" | "timestamp_tz",
                        _,
                    ) => return None,
                    Access::Method("datetime", args) => Value::datetime(args.as_slice().first()),
                    Access::Filter(test) => {
                        classify(test, item, variable)?;
                        item
                    }
                    Access::Index(ranges) => {
                        for range in ranges {
                            let (from, to) = range.ok()?;
                            classify(from, current, variable)?;
                            if let Some(end) = to {
                                classify(end, current, variable)?;
                            }
                        }
                        Other
                    }
                    _ => Other,
                };
                steps = tail;
            }
            item
        }
        Op::Binary(op, a, b) => {
            let left = classify(a, current, variable)?;
            let right = classify(b, current, variable)?;
            if matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=")
                && left != Other
                && right != Other
                && (left == UnknownZone || left != right)
            {
                return None;
            }
            Other
        }
        Op::Unary(_, a) | Op::Regex(a, ..) => {
            classify(a, current, variable)?;
            Other
        }
        Op::Root | Op::Literal(_) | Op::Last => Other,
    })
}

pub fn immutable_json_path(raw: &[u8], variable: impl Fn(&str) -> Option<Oid>) -> bool {
    let Ok(raw) = charset::decode_utf8(raw) else {
        return false;
    };
    let Ok(bytes) = parsed(raw) else { return false };
    Program::read(&bytes)
        .ok()
        .and_then(|p| classify(p.expr, Value::Other, &variable))
        .is_some()
}
