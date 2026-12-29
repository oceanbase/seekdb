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

//! Evaluate row-independent expressions without exposing executable programs.

use query::Expr;
use sql_types::postgres::routines::Volatility;
use values::ScalarValue;

/// SQL supplies the same scalar semantics used at execution. None declines
/// the optimization, including on evaluation errors. A SQL NULL is a value.
pub trait ExpressionEvaluator {
    fn try_evaluate(&self, expression: &Expr, parameters: &[ScalarValue]) -> Option<ScalarValue>;

    /// Use the same routine resolution as a projected aggregate input.
    fn try_evaluate_aggregate_argument(&self, expression: &Expr) -> Option<ScalarValue>;
}

impl dyn ExpressionEvaluator + '_ {
    /// Never capture a parameter or evaluate a non-immutable call in a reusable plan.
    pub fn constant_value(&self, expression: &Expr) -> Option<ScalarValue> {
        if expression.depends_on_row()
            || expression.uses_parameter()
            || expression.exceeds_volatility(Volatility::Immutable)
        {
            return None;
        }
        self.try_evaluate(expression, &[])
    }

    pub(crate) fn constant_integer(&self, expression: &Expr) -> Option<i64> {
        self.constant_value(expression)?.as_i64().ok()?
    }
}
