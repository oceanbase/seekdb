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

//! Build write plans and row expressions, and describe optimized queries for SQL.

mod expression;
mod layout;
mod projection;
mod query;
mod write;

pub use layout::bind_output;
pub use expression::{build_default_assignment, build_row_assignment, build_session_assignment, build_session_expression};
pub use optimizer::physical_planner::{build_row_expression, PlanBuildError};
pub use projection::{build_row_projection, RowProjection};
pub use query::{build_init, build_query, BuiltQuery, OutputColumn};
pub use write::{build_write, BuiltWrite, ColumnDefault, WriteColumn};
