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

//! Select access paths and construct executable SQL plans.

mod access;
mod lower;
mod query;

pub use access::{full_hash_clause, integer_intervals, key_comparison};
pub use lower::{prepare_subject_comparison, project_row, RowProjection, ColumnDefault, LoweredQuery, LoweredWrite, LoweringError, WriteColumn};
pub use query::{order_scan_filters, contradiction, generate, ColumnOrigin, ColumnOrigins, ExtremumPath, JoinMethods, JoinPartition, OrderedIndex, ParallelScan, PartitionParallelism, PlanCatalog, ScanTable, TargetObserver, TargetOrigin};

use ::query::BoundWrite;
use executor::plan::PrimaryKeySelection;

pub fn row_predicate(predicate: &::query::Predicate) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::standalone(&[]).predicate(predicate)
}

/// Compile a bound schema expression against the actual physical column order.
pub fn row_expression(
    expr: &::query::Expr,
    columns: &[u64],
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::standalone(columns).expression(expr)
}

/// Compile an expression whose caller supplies session services, including
/// RETURNING projections and user-defined aggregate callbacks.
pub fn session_expression(
    expr: &::query::Expr,
    columns: &[u64],
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::new(columns).expression(expr)
}

/// Use the same destination assignment as INSERT and UPDATE during a rewrite.
pub fn row_assignment(
    expr: &::query::Expr,
    columns: &[u64],
    target: sql_types::SqlType,
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::standalone(columns).assignment(expr, target)
}

pub fn plan_write(write: BoundWrite, columns: &[WriteColumn]) -> Result<LoweredWrite, LoweringError> {
    let selection = match &write {
        BoundWrite::Insert { .. } => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            let keys = access::search_keys(filter);
            let mut parts = columns.iter().filter(|column| column.key_position.is_some());
            let compact = parts.next().filter(|c| c.sql_type.base_type().is_signed_integer() && parts.next().is_none());
            access::primary_access(&keys, compact.map(|column| column.id))
        }
    };
    lower::generate_write(write, columns, selection)
}
