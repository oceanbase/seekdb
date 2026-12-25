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

//! Bind standalone expressions for SQL and table rewrites.

use crate::PlanBuildError;
use optimizer::physical_planner::PhysicalExprBuilder;
use physical_expr::PhysicalExpr;
use query::Expr;
use sql_types::SqlType;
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
