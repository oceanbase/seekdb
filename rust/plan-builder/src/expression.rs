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

//! Compile expressions for planning, executable operators and SQL callers.

mod compiler;

pub use compiler::{build_row_expression, PlanBuildError};
pub(crate) use compiler::{
    check_projection, output_column, resolved_type, target_column, visit_group_inputs,
    PhysicalExprBuilder,
};
use physical_expr::PhysicalExpr;
use query::Expr;
use sql_types::SqlType;
use std::sync::Arc;
use values::ScalarValue;

/// Compile a temporary expression for one optimization-time evaluation.
/// The returned value owns its data. No evaluation state escapes the call.
pub struct ScalarEvaluator;

impl optimizer::ExpressionEvaluator for ScalarEvaluator {
    fn try_evaluate(&self, expression: &Expr, parameters: &[ScalarValue]) -> Option<ScalarValue> {
        let program = build_row_expression(expression, &[]).ok()?;
        physical_expr::with_standalone_context(|context| {
            program.evaluate_with_values(&[], parameters, context)
        })
        .ok()
    }

    fn try_evaluate_aggregate_argument(&self, expression: &Expr) -> Option<ScalarValue> {
        build_session_expression(expression, &[])
            .ok()?
            .evaluate(&[])
            .ok()
    }
}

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
    PhysicalExprBuilder::new(&[]).assignment(expr, target)
}

/// Use the same destination assignment as INSERT and UPDATE during a rewrite.
pub fn build_row_assignment(
    expr: &Expr,
    columns: &[u64],
    target: SqlType,
) -> Result<Arc<PhysicalExpr>, PlanBuildError> {
    PhysicalExprBuilder::standalone(columns).assignment(expr, target)
}
