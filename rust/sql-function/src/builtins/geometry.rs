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

pub(crate) fn path_inter(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::boolean(intersection(call, true)?.is_some()))
}

pub(crate) fn path_intersection_point(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // The point-returning export only visits adjacent input vertices.
    Ok(intersection(call, false)?
        .map(|p| super::cast::text(p.to_string()))
        .unwrap_or(ScalarValue::NULL))
}
