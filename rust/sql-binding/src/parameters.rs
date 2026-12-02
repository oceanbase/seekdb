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

use sql_parser::Node;

use crate::types::ColumnType;

pub enum ParameterLookup {
    Prepare,
    Value(ParameterType),
    Missing,
    Unsupported,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ParameterType {
    Null,
    Scalar(ColumnType),
}

#[derive(Clone, Copy, PartialEq)]
pub enum BoundParameter {
    Prepare { index: usize },
    Value { index: usize, ty: ParameterType },
}

pub trait ParameterFacts {
    fn parameter(&self, index: usize) -> ParameterLookup;
    fn projection_template(&self, projection: &Node) -> Option<ProjectionTemplate>;
}

pub struct ProjectionTemplate {
    pub name: Vec<u8>,
    pub questions: Vec<usize>,
    pub parameters: Vec<usize>,
    pub negative_parameters: Vec<usize>,
    pub escaped_string: bool,
    pub null_literal: bool,
}
