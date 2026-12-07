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

use sql_scalar::{NodeId, Program, RowLayout};

pub enum RowSelection {
    Full,
    PrimaryKey(i64),
}

pub struct Projection {
    pub expressions: Program,
    pub filter: Vec<NodeId>,
    pub projection: Vec<NodeId>,
    pub output: RowLayout,
}

pub enum TableAccess<I> {
    Base(RowSelection),
    Index { storage: I, value: sql_scalar::Value },
    ParallelScan,
}

pub struct ProjectPlan<I> {
    pub input: I,
    pub project: Projection,
}

pub struct LimitPlan<I> {
    pub input: I,
    pub count: u64,
}
