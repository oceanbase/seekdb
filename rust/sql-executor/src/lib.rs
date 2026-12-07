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

use physical_plan::Projection;
use sql_scalar::{Error, NodeId, Program, Row, Truth, Value};

pub fn matches_filter(program: &Program, filter: &[NodeId], row: &impl Row) -> Result<bool, Error> {
    for &test in filter {
        if program.evaluate_row(test, row)?.truth()? != Truth::True {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn project<'a>(plan: &'a Projection, row: &'a impl Row) -> impl Iterator<Item = Result<Value, Error>> + 'a {
    plan.projection.iter().map(|&column| plan.expressions.evaluate_row(column, row))
}
