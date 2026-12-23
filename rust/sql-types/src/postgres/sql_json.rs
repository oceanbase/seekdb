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

//! SQL/JSON expressions have syntax-specific options and no pg_proc identity.
use super::Oid;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum JsonKind {
    Value,
    Array,
    Object,
    Scalar,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum PathFunction {
    Exists,
    Value,
    Query,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Wrapper {
    None,
    Conditional,
    Always,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Behavior {
    Error,
    Null,
    True,
    False,
    Unknown,
    Array,
    Object,
    Default,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PathSpec {
    pub function: PathFunction,
    pub wrapper: Wrapper,
    pub omit_quotes: bool,
    pub passing: u16,
    pub mutable: bool,
    pub empty: Behavior,
    pub error: Behavior,
}

impl PathSpec {
    // The first two arguments are the context item and path, then each
    // PASSING name/value pair. DEFAULT expressions must be evaluated lazily.
    pub fn inputs(self) -> usize {
        2 + 2 * usize::from(self.passing)
    }
    pub fn arity(self) -> usize {
        self.inputs()
            + usize::from(self.empty == Behavior::Default)
            + usize::from(self.error == Behavior::Default)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum SqlJson {
    Parse {
        unique: bool,
    },
    Scalar,
    Serialize,
    ArrayQuery {
        formatted: bool,
    },
    Aggregate {
        object: bool,
        absent: bool,
        unique: bool,
    },
    Format {
        utf8: bool,
    },
    Object {
        absent: bool,
        unique: bool,
    },
    Array {
        absent: bool,
    },
    Is {
        kind: JsonKind,
        unique: bool,
        negated: bool,
    },
    Path(PathSpec),
    Table(TableOp),
}

/// JSON_TABLE is a tree of row patterns and output expressions.
/// The root has a name, path, document, PASSING pairs and columns.
/// A nested row pattern has a name, path and columns. A value column
/// has a name, path and optional lazy default expressions.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TableOp {
    Root { passing: u16, error: Behavior },
    Nested,
    Column(PathSpec),
    Ordinality,
}

impl TableOp {
    pub fn inputs(self) -> usize {
        match self {
            Self::Root { passing, .. } => 3 + 2 * usize::from(passing),
            Self::Nested => 2,
            Self::Column(spec) => spec.arity(),
            Self::Ordinality => 1,
        }
    }
}

impl SqlJson {
    pub fn name(self) -> &'static str {
        match self {
            Self::Table(_) => "json_table",
            Self::Path(spec) => match spec.function {
                PathFunction::Exists => "json_exists",
                PathFunction::Value => "json_value",
                PathFunction::Query => "json_query",
            },
            Self::Parse { .. } => "json",
            Self::Scalar => "json_scalar",
            Self::Serialize => "json_serialize",
            Self::Aggregate { object: true, .. } => "json_objectagg",
            Self::Aggregate { object: false, .. } => "json_arrayagg",
            Self::Object { .. } => "json_object",
            Self::Array { .. } | Self::ArrayQuery { .. } => "json_array",
            Self::Is { .. } | Self::Format { .. } => "?column?",
        }
    }

    pub fn accepts_arity(self, count: usize) -> bool {
        match self {
            Self::Object { .. } => count.is_multiple_of(2),
            Self::Array { .. } => true,
            Self::ArrayQuery { .. } => count == 2,
            Self::Table(op @ (TableOp::Root { .. } | TableOp::Nested)) => count > op.inputs(),
            Self::Table(op) => count == op.inputs(),
            Self::Path(spec) => spec.arity() == count,
            _ => count == 1,
        }
    }

    /// The transition function is an ordinary aggregate. Keep its ORDER BY
    /// inside the constructor and its FILTER and OVER clauses outside it.
    pub fn render_aggregate(
        self,
        fields: &[String],
        order: &str,
        returning: Oid,
    ) -> Option<String> {
        let Self::Aggregate {
            object,
            absent,
            unique,
        } = self
        else {
            return None;
        };
        let mut inner = match fields {
            [arg] if !object => arg.clone(),
            [key, value] if object => format!("{key} : {value}"),
            _ => return None,
        };
        inner.push_str(order);
        if object && absent {
            inner.push_str(" ABSENT ON NULL");
        }
        if !object && !absent {
            inner.push_str(" NULL ON NULL");
        }
        if unique {
            inner.push_str(" WITH UNIQUE KEYS");
        }
        Some(format!(
            "{}({inner} RETURNING {})",
            self.name().to_ascii_uppercase(),
            returning.display_name()
        ))
    }

    pub fn render(self, fields: &[String], returning: Oid, plan: bool) -> Option<String> {
        self.render_typed(fields, returning.display_name(), plan)
    }

    pub fn render_typed(self, fields: &[String], ty: &str, plan: bool) -> Option<String> {
        if !self.accepts_arity(fields.len()) {
            return None;
        }
        let mut parts = Vec::new();
        let mut options = Vec::new();
        match self {
            Self::Path(spec) => {
                let mut result = format!(
                    "{}({}, {}",
                    self.name().to_ascii_uppercase(),
                    fields[0],
                    fields[1]
                );
                for (i, pair) in fields[2..spec.inputs()].chunks_exact(2).enumerate() {
                    result.push_str(if i == 0 { " PASSING " } else { ", " });
                    result.push_str(&pair[1]);
                    result.push_str(" AS ");
                    let name = pair[0].strip_suffix("::text").unwrap_or(&pair[0]);
                    result.push_str(&super::identifier::quote(
                        name.trim_matches(char::from(39)).to_owned(),
                    ));
                }
                if spec.function != PathFunction::Exists {
                    result.push_str(&format!(" RETURNING {ty}"));
                }
                match spec.wrapper {
                    Wrapper::None if spec.function == PathFunction::Query => {
                        result.push_str(" WITHOUT WRAPPER")
                    }
                    Wrapper::None => (),
                    Wrapper::Always => result.push_str(" WITH UNCONDITIONAL WRAPPER"),
                    Wrapper::Conditional => result.push_str(" WITH CONDITIONAL WRAPPER"),
                }
                if spec.omit_quotes {
                    result.push_str(" OMIT QUOTES");
                } else if spec.function == PathFunction::Query {
                    result.push_str(" KEEP QUOTES");
                }
                let mut defaults = fields[spec.inputs()..].iter();
                for (behavior, clause) in [(spec.empty, "EMPTY"), (spec.error, "ERROR")] {
                    let behavior = match behavior {
                        Behavior::Null => continue,
                        Behavior::Error => "ERROR",
                        Behavior::True => "TRUE",
                        Behavior::False if spec.function == PathFunction::Exists => continue,
                        Behavior::False => "FALSE",
                        Behavior::Unknown => "UNKNOWN",
                        Behavior::Array => "EMPTY ARRAY",
                        Behavior::Object => "EMPTY OBJECT",
                        Behavior::Default => &format!("DEFAULT {}", defaults.next()?),
                    };
                    result.push_str(&format!(" {behavior} ON {clause}"));
                }
                result.push(')');
                return Some(result);
            }
            Self::Is {
                kind,
                unique,
                negated,
            } => {
                let target = match kind {
                    JsonKind::Value => "",
                    JsonKind::Array => " ARRAY",
                    JsonKind::Object => " OBJECT",
                    JsonKind::Scalar => " SCALAR",
                };
                let keys = if unique { " WITH UNIQUE KEYS" } else { "" };
                let test = format!("{} IS JSON{target}{keys}", fields[0]);
                return Some(match (negated, plan) {
                    (true, true) => format!("(NOT ({test}))"),
                    (false, true) => format!("({test})"),
                    (true, false) => format!("NOT {test}"),
                    (false, false) => test,
                });
            }
            Self::Format { utf8 } => {
                let enc = if utf8 { " ENCODING UTF8" } else { "" };
                return Some(format!("{} FORMAT JSON{enc}", fields[0]));
            }
            Self::Object { absent, unique } => {
                for pair in fields.chunks_exact(2) {
                    parts.push(format!("{} : {}", pair[0], pair[1]));
                }
                if absent {
                    options.push("ABSENT ON NULL");
                }
                if unique {
                    options.push("WITH UNIQUE KEYS");
                }
                options.extend(["RETURNING", ty]);
            }
            Self::Array { absent } => {
                parts.extend_from_slice(fields);
                if !absent {
                    options.push("NULL ON NULL");
                }
                options.extend(["RETURNING", ty]);
            }
            Self::Serialize => {
                parts.extend_from_slice(fields);
                options.extend(["RETURNING", ty]);
            }
            Self::Parse { unique } => {
                parts.extend_from_slice(fields);
                if unique {
                    options.push("WITH UNIQUE KEYS");
                }
            }
            Self::Aggregate { .. } => return Some(fields[0].clone()),
            Self::ArrayQuery { .. } => return None,
            Self::Table(_) => return None,
            Self::Scalar => parts.extend_from_slice(fields),
        }
        let mut inner = parts.join(", ");
        if !options.is_empty() {
            if !inner.is_empty() {
                inner.push(' ');
            }
            inner.push_str(&options.join(" "));
        }
        Some(format!("{}({inner})", self.name().to_ascii_uppercase()))
    }
}
