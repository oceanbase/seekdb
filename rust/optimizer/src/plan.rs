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

//! The complete operator tree returned by the optimizer. Subplans use the same
//! operator types as the root, including recursive and partitioned inputs.

use crate::physical_planner::ColumnOrigins;
pub use physical_plan::PhysicalNode as PlanNode;
use std::collections::BTreeMap;

pub struct OptimizedPlan<'sql, T, I> {
    pub root: PlanNode<T, I>,
    pub output: sql_types::RowLayout,
    pub parameters: BTreeMap<usize, sql_types::SqlType>,
    pub targets: Vec<query::TargetEntry<'sql>>,
    pub origins: ColumnOrigins,
}
