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

//! SQL/JSON expression options shared by syntax, stored queries and execution.
//! Default expressions remain regular operands so they can be evaluated lazily.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Exists,
    Value,
    Query,
    Table,
    Nested,
    Ordinality,
    Object,
    Scalar,
    Serialize,
    Parse,
    IsJson,
    ArrayQuery,
    Array,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Behavior {
    #[default]
    Implicit,
    Null,
    Error,
    Default,
    EmptyArray,
    EmptyObject,
    True,
    False,
    Unknown,
}

impl Behavior {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Implicit => "",
            Self::Null => "NULL",
            Self::Error => "ERROR",
            Self::Default => "DEFAULT",
            Self::EmptyArray => "EMPTY ARRAY",
            Self::EmptyObject => "EMPTY OBJECT",
            Self::True => "TRUE",
            Self::False => "FALSE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Wrapper {
    #[default]
    Without,
    Conditional,
    Unconditional,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Encoding {
    #[default]
    Unspecified,
    Utf8,
    Utf16,
    Invalid,
    Utf32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Shape {
    #[default]
    Value,
    Object,
    Array,
    Scalar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub op: Operation,
    pub empty: Behavior,
    pub error: Behavior,
    pub wrapper: Wrapper,
    pub omit_quotes: bool,
    pub format_json: bool,
    pub encoding: Encoding,
    pub column: bool,
    pub immutable: bool,
    /// Metadata plans need input coercion but must not evaluate typed defaults.
    #[serde(skip)]
    pub defer_defaults: bool,
    pub unique: bool,
    pub absent: bool,
    pub shape: Shape,
}

impl Options {
    pub fn new(op: Operation) -> Self {
        Self {
            op,
            empty: Behavior::Implicit,
            error: Behavior::Implicit,
            wrapper: Wrapper::Without,
            omit_quotes: false,
            format_json: false,
            encoding: Encoding::Unspecified,
            column: false,
            immutable: false,
            defer_defaults: false,
            unique: false,
            absent: false,
            shape: Shape::Value,
        }
    }
    pub fn name(self) -> &'static str {
        match self.op {
            Operation::Exists => "json_exists",
            Operation::Value => "json_value",
            Operation::Query => "json_query",
            Operation::Table => "json_table",
            Operation::Ordinality => "ordinality",
            Operation::Nested => "nested",
            Operation::Object => "json_object",
            Operation::Scalar => "json_scalar",
            Operation::Serialize => "json_serialize",
            Operation::Parse => "json",
            Operation::IsJson => "is_json",
            Operation::ArrayQuery | Operation::Array => "json_array",
        }
    }
}

impl Options {
    pub fn has_context(self) -> bool {
        !self.column
            && matches!(
                self.op,
                Operation::Exists | Operation::Value | Operation::Query | Operation::Table
            )
    }

    /// Both catalog deparsing and EXPLAIN render the same argument layout.
    /// The third context operand is rendered as a PASSING list by the caller.
    pub fn render(
        self,
        args: &[String],
        target: &str,
        result: &crate::SqlType,
        widths: impl Iterator<Item = Option<usize>>,
    ) -> Option<String> {
        use Operation::*;
        let mut sql = self.name().to_ascii_uppercase();
        let unique = if self.unique { " WITH UNIQUE KEYS" } else { "" };
        match self.op {
            ArrayQuery => return Some(format!("COALESCE({}, '[]')::{target}", args.first()?)),
            IsJson => {
                let kind = match self.shape {
                    Shape::Value => "",
                    Shape::Object => " OBJECT",
                    Shape::Array => " ARRAY",
                    Shape::Scalar => " SCALAR",
                };
                return Some(format!("({} IS JSON{kind}{unique})", args.first()?));
            }
            Array => {
                let nulls = if self.absent { "" } else { " NULL ON NULL" };
                return Some(format!("JSON_ARRAY({}{nulls} RETURNING {target})", args.join(", ")));
            }
            Object => {
                let pairs = args
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| format!("{} VALUE {}", p[0], p[1]))
                    .collect::<Vec<_>>()
                    .join(", ");
                let nulls = if self.absent { " ABSENT ON NULL" } else { "" };
                return Some(format!("{sql}({pairs}{nulls}{unique} RETURNING {target})"));
            }
            Parse | Scalar => return Some(format!("{sql}({}{unique})", args.first()?)),
            Serialize => return Some(format!("{sql}({} RETURNING {target})", args.first()?)),
            Ordinality => return Some("FOR ORDINALITY".to_string()),
            _ => {}
        }
        let mut rest = if self.has_context() {
            let [doc, path, passing, tail @ ..] = args else {
                return None;
            };
            let path = path.strip_suffix("::jsonpath").unwrap_or(path);
            sql.push_str(&format!("({doc}, {path}{passing}"));
            if matches!(self.op, Value | Query) {
                sql.push_str(&format!(" RETURNING {target}"));
            }
            tail.iter()
        } else {
            let [path, tail @ ..] = args else { return None };
            let path = path.strip_suffix("::jsonpath").unwrap_or(path);
            let prefix = match self.op {
                Nested => "NESTED".to_owned(),
                Exists => format!("{target} EXISTS"),
                Query if self.format_json => format!("{target} FORMAT JSON"),
                _ => target.to_owned(),
            };
            sql = format!("{prefix} PATH {path}");
            tail.iter()
        };
        if matches!(self.op, Table | Nested) {
            let mut names = result.record_fields()?.iter();
            let mut cols = Vec::new();
            let skip = args.len() - rest.len();
            for (col, width) in rest.by_ref().zip(widths.skip(skip)) {
                if let Some(width) = width {
                    for _ in 0..width {
                        names.next()?;
                    }
                    cols.push(col.clone());
                } else {
                    let name = names.next()?.0.replace('"', "\"\"");
                    cols.push(format!("\"{name}\" {col}"));
                }
            }
            sql.push_str(&format!(" COLUMNS ({})", cols.join(", ")));
        }
        sql.push_str(match self.wrapper {
            Wrapper::Without => "",
            Wrapper::Conditional => " WITH CONDITIONAL ARRAY WRAPPER",
            Wrapper::Unconditional => " WITH ARRAY WRAPPER",
        });
        if self.omit_quotes {
            sql.push_str(" OMIT QUOTES");
        }
        for (when, action) in [("EMPTY", self.empty), ("ERROR", self.error)] {
            let action = match action {
                Behavior::Implicit => continue,
                Behavior::Default => {
                    sql.push_str(" DEFAULT");
                    rest.next()?
                }
                _ => action.keyword(),
            };
            sql.push_str(&format!(" {action} ON {when}"));
        }
        if self.has_context() {
            sql.push(')');
        }
        Some(sql)
    }
}
