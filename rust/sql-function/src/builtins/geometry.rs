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

use crate::{FunctionCall, FunctionError};
use sql_types::postgres::{Circle, Point};
use values::ScalarValue;

fn circle(call: &FunctionCall<'_>, index: usize) -> Result<Circle, FunctionError> {
    Circle::parse(&call.text(index)?).map_err(|_| FunctionError::InvalidText)
}

pub(crate) fn circle_center(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(super::cast::text(circle(call, 0)?.center.to_string()))
}

pub(crate) fn circle_overlap(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::boolean(circle(call, 0)?.overlaps(circle(call, 1)?)))
}

pub(crate) fn point_ne(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let point = |index| Point::parse(&call.text(index)?).map_err(|_| FunctionError::InvalidText);
    let (a, b) = (point(0)?, point(1)?);
    let equal = |x: f64, y: f64| x == y || (x - y).abs() <= 1e-6;
    Ok(ScalarValue::boolean(!equal(a.0, b.0) || !equal(a.1, b.1)))
}
