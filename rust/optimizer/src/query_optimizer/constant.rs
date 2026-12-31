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

use crate::physical_planner::PhysicalExprBuilder;
use query::Expr;
use values::ScalarValue;

pub fn constant_integer(expr: &Expr) -> Option<i64> {
    constant_value(expr)?.as_i64().ok()?
}

pub fn constant_value(expr: &Expr) -> Option<ScalarValue> {
    if expr.depends_on_row()
        || expr.uses_parameter()
        || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
    {
        return None;
    }
    PhysicalExprBuilder::standalone(&[]).fold_constant(expr, &[])
}
