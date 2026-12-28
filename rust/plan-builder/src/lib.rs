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

//! Bind optimized logical plans and row expressions to executable operators.

mod lower;
mod expression;
mod projection;
mod query;
mod write;

pub use expression::{build_default_assignment, build_row_assignment, build_session_expression};
pub use expression_builder::{build_row_expression, PlanBuildError};
pub use lower::{
    false_gate, finish_statement, full_hash_clause, integer_intervals, membership,
    partition_exists, prepared, CatalogKey, ColumnOrigin, ColumnOrigins, ExtremumPath,
    JoinMethods, JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism,
    PlanCatalog, ScanTable, TargetObserver, TargetOrigin,
};
pub use projection::{build_row_projection, RowProjection};
pub use query::{build_init, build_query, BuiltQuery, OutputColumn};
pub use write::{build_write, write_startup, BuiltWrite, ColumnDefault, WriteColumn};
