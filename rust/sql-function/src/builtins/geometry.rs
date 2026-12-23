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
use sql_types::postgres::{Circle, Geometry, Point};
use values::ScalarValue;

pub(crate) fn construct_point(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let coordinate = |index| call.value(index)?.as_float()?.ok_or(FunctionError::TypeMismatch);
    Ok(super::cast::text(Point(coordinate(0)?, coordinate(1)?).to_string()))
}

fn point(call: &FunctionCall<'_>, index: usize) -> Result<Point, FunctionError> {
    Point::parse(&call.text(index)?).map_err(|_| FunctionError::InvalidText)
}

pub(crate) fn construct_segment(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let segment = Geometry::Segment([point(call, 0)?, point(call, 1)?]);
    Ok(super::cast::text(segment.to_string()))
}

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
    let (a, b) = (point(call, 0)?, point(call, 1)?);
    let equal = |x: f64, y: f64| x == y || (x - y).abs() <= 1e-6;
    Ok(ScalarValue::boolean(!equal(a.0, b.0) || !equal(a.1, b.1)))
}

fn crossing(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (ex, ey) = (d.0 - c.0, d.1 - c.1);
    let det = dx * ey - dy * ex;
    if det == 0.0 {
        return None;
    }
    let t = ((c.0 - a.0) * ey - (c.1 - a.1) * ex) / det;
    let p = Point(a.0 + t * dx, a.1 + t * dy);
    let on = |u: Point, v: Point| {
        let distance = |x: Point, y: Point| (x.0 - y.0).hypot(x.1 - y.1);
        (distance(p, u) + distance(p, v) - distance(u, v)).abs() <= 1e-6
    };
    (on(a, b) && on(c, d)).then_some(p)
}

fn intersection(call: &FunctionCall<'_>, close: bool) -> Result<Option<Point>, FunctionError> {
    use sql_types::Oid;
    let path = |index| {
        let Geometry::Path { closed, mut points } = Geometry::parse(&call.text(index)?, Oid::PATH)
            .map_err(|_| FunctionError::InvalidText)? else {
            return Err(FunctionError::InvalidText);
        };
        if closed && close && !points.is_empty() {
            points.push(points[0]);
        }
        Ok(points)
    };
    let (a, b) = (path(0)?, path(1)?);
    Ok(a.windows(2).find_map(|u| {
        b.windows(2).find_map(|v| crossing(u[0], u[1], v[0], v[1]))
    }))
}

// PostgreSQL path ordering compares vertex counts, independent of closure.
pub(crate) fn path_compare(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure;
    let count = |index| {
        let Geometry::Path { points, .. } = Geometry::parse(&call.text(index)?, sql_types::Oid::PATH)
            .map_err(|_| FunctionError::InvalidText)? else {
            return Err(FunctionError::InvalidText);
        };
        Ok(points.len())
    };
    let (a, b) = (count(0)?, count(1)?);
    Ok(ScalarValue::boolean(match call.info.description.function_oid {
        procedure::PATH_N_LT => a < b,
        procedure::PATH_N_GT => a > b,
        procedure::PATH_N_EQ => a == b,
        procedure::PATH_N_LE => a <= b,
        procedure::PATH_N_GE => a >= b,
        _ => return Err(FunctionError::InvalidProgram),
    }))
}

pub(crate) fn path_inter(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::boolean(intersection(call, true)?.is_some()))
}

pub(crate) fn path_intersection_point(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // The point-returning export only visits adjacent input vertices.
    Ok(intersection(call, false)?
        .map(|p| super::cast::text(p.to_string()))
        .unwrap_or(ScalarValue::NULL))
}

pub(crate) fn path_closure(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure;
    let Geometry::Path { closed, points } = Geometry::parse(&call.text(0)?, sql_types::Oid::PATH)
        .map_err(|_| FunctionError::InvalidText)? else {
        return Err(FunctionError::InvalidText);
    };
    let closed = match call.info.description.function_oid {
        procedure::ISOPEN => return Ok(ScalarValue::boolean(!closed)),
        procedure::ISCLOSED => return Ok(ScalarValue::boolean(closed)),
        procedure::POPEN => false,
        procedure::PCLOSE => true,
        _ => return Err(FunctionError::InvalidProgram),
    };
    Ok(super::cast::text(Geometry::Path { closed, points }.to_string()))
}

fn checked_float(result: f64, a: f64, b: f64) -> Result<f64, FunctionError> {
    if result.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(float_range_error("value out of range: overflow"));
    }
    Ok(result)
}

fn float_range_error(message: &'static str) -> FunctionError {
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, message,
    )))
}

fn circle_area(radius: f64) -> Result<f64, FunctionError> {
    let square = checked_float(radius * radius, radius, radius)?;
    if square == 0.0 && radius != 0.0 {
        return Err(float_range_error("value out of range: underflow"));
    }
    let pi = std::f64::consts::PI;
    checked_float(square * pi, square, pi)
}

pub(crate) fn circle_measure(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure;
    let r = circle(call, 0)?.radius;
    let value = match call.info.description.function_oid {
        procedure::CIRCLE_RADIUS => r,
        procedure::CIRCLE_DIAMETER => checked_float(r * 2.0, r, 2.0)?,
        procedure::CIRCLE_AREA => circle_area(r)?,
        _ => return Err(FunctionError::InvalidProgram),
    };
    Ok(ScalarValue::double(value))
}

pub(crate) fn circle_distance(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (a, b) = (circle(call, 0)?, circle(call, 1)?);
    let diff = |a: f64, b: f64| checked_float(a - b, a, b);
    let x = diff(a.center.0, b.center.0)?;
    let y = diff(a.center.1, b.center.1)?;
    let centers = checked_float(x.hypot(y), x, y)?;
    let radii = checked_float(a.radius + b.radius, a.radius, b.radius)?;
    let gap = diff(centers, radii)?;
    Ok(ScalarValue::double(if gap < 0.0 { 0.0 } else { gap }))
}

pub(crate) fn circle_compare(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure;
    let a = circle_area(circle(call, 0)?.radius)?;
    let b = circle_area(circle(call, 1)?.radius)?;
    // PostgreSQL geometry compares areas with an absolute tolerance.
    // All six comparisons are false for NaN, including inequality.
    const EPSILON: f64 = 1e-6;
    Ok(ScalarValue::boolean(match call.info.description.function_oid {
        procedure::CIRCLE_EQ => a == b || (a - b).abs() <= EPSILON,
        procedure::CIRCLE_NE => a != b && (a - b).abs() > EPSILON,
        procedure::CIRCLE_LT => a + EPSILON < b,
        procedure::CIRCLE_GT => a > b + EPSILON,
        procedure::CIRCLE_LE => a <= b + EPSILON,
        procedure::CIRCLE_GE => a + EPSILON >= b,
        _ => return Err(FunctionError::InvalidProgram),
    }))
}

pub(crate) fn construct_line(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::{Line, PointError};
    let line = Line::through(point(call, 0)?, point(call, 1)?).map_err(|err| match err {
        PointError::InvalidLine(message) => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE, message,
        ))),
        _ => super::cast::geometry_input_error(err),
    })?;
    Ok(super::cast::text(line.to_string()))
}

pub(crate) fn line_eq(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::Line;
    let line = |i| Line::parse(&call.text(i)?).map_err(super::cast::geometry_input_error);
    let equal = line(0)?.equivalent(line(1)?).map_err(super::cast::geometry_input_error)?;
    Ok(ScalarValue::boolean(equal))
}
