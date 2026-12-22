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

//! Query -> logic -> prep -> path selection -> plan. Only codegen binds execution slots.

mod logic;
mod planner;
pub mod prep;

pub use logic::{key_output, logical_plan, LogicalPlan, RowLimit, ScalarProbe, SubqueryTest, Unsupported};
pub use planner::scan::access;
