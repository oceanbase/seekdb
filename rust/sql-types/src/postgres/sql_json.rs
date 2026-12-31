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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Wrapper {
    #[default]
    Without,
    Conditional,
    Unconditional,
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
    pub column: bool,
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
            column: false,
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
        }
    }
}
