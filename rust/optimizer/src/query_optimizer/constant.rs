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

use query::Expr;
use values::ScalarValue;

pub fn constant_integer(expr: &Expr) -> Option<i64> {
    constant_value(expr)?.as_i64().ok()?
}

fn evaluate_constant(expr: &query::Expr) -> Option<Result<ScalarValue, physical_plan::expression::Error>> {
    if expr.depends_on_row()
        || expr.uses_parameter()
        || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
    {
        return None;
    }
    Some(
        crate::physical_planner::build_row_expression(expr, &[])
            .ok()?
            .evaluate(&[]),
    )
}

pub fn constant_value(expr: &query::Expr) -> Option<ScalarValue> {
    evaluate_constant(expr)?.ok()
}

// A nonconstant test cannot prove a result arm dead. Plan its immutable
// result even if no input row will select it. Stop at a known true test.
pub(super) fn plan_case_constants(expr: &query::Expr) -> Result<(), physical_plan::expression::Error> {
    let query::Expr::Case(case) = expr else {
        return Ok(());
    };
    if case.operand.is_some() {
        return Ok(());
    }
    let check = |value: &query::Expr| -> Result<(), physical_plan::expression::Error> {
        match evaluate_constant(value) {
            Some(Err(physical_plan::expression::Error::MissingInput)) | Some(Ok(_)) => Ok(()),
            Some(Err(error)) => Err(error),
            None => plan_case_constants(value),
        }
    };
    for [condition, result] in &case.arms {
        match constant_value(condition).and_then(|v| v.truth().ok()) {
            Some(values::Truth::True) => return check(result),
            Some(_) => continue,
            None => check(result)?,
        }
    }
    check(&case.otherwise)
}
