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
}

impl SqlJson {
    pub fn name(self) -> &'static str {
        match self {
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
        if !self.accepts_arity(fields.len()) {
            return None;
        }
        let mut parts = Vec::new();
        let mut options = Vec::new();
        let ty = returning.display_name();
        match self {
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
