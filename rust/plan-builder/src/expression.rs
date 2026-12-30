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

//! Bind expressions and row projections for SQL and table rewrites.

use crate::{PlanBuildError, WriteColumn};
use optimizer::physical_planner::{target_column, PhysicalExprBuilder};
use physical_expr::PhysicalExpr;
use query::{Expr, TargetEntry};
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Compile an expression whose caller supplies session services, including
/// RETURNING projections and user-defined aggregate callbacks.
pub fn build_session_expression(
    expr: &Expr,
    columns: &[u64],
) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
    PhysicalExprBuilder::new(columns).expression(expr)
}

/// Build a column or domain default that can call session routines without an input row.
pub fn build_default_assignment(
    expr: &Expr,
    target: SqlType,
) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
    build_session_assignment(expr, &[], target)
}

/// Compile an assignment whose expression may invoke the session's language handler.
pub fn build_session_assignment(
    expr: &Expr,
    columns: &[u64],
    target: SqlType,
) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
    PhysicalExprBuilder::new(columns).assignment(expr, target)
}

/// Use the same destination assignment as INSERT and UPDATE during a rewrite.
pub fn build_row_assignment(
    expr: &Expr,
    columns: &[u64],
    target: SqlType,
) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
    PhysicalExprBuilder::standalone(columns).assignment(expr, target)
}

pub struct RowProjection {
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub columns: Vec<ColumnDesc>,
    pub expressions: Vec<Arc<PhysicalExpr>>,
}

/// Bind the target list against one physical row, with ordinary statement parameters and calls.
pub fn build_row_projection(
    items: &[TargetEntry<'_>],
    columns: &[WriteColumn],
) -> Result<RowProjection, PlanBuildError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut builder = PhysicalExprBuilder::new(&ids);
    let columns = items.iter().map(target_column).collect::<Result<_, _>>()?;
    let expressions = items
        .iter()
        .map(|item| builder.expression(&item.expression))
        .collect::<Result<_, _>>()?;
    Ok(RowProjection {
        parameter_types: builder.parameter_types(),
        columns,
        expressions,
    })
}
