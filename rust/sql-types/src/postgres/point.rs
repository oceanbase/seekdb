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

//! PostgreSQL point input and output use two double precision coordinates.
use super::FloatText;
use std::fmt;

#[derive(Debug, Clone, Copy)]
pub struct Point(pub f64, pub f64);

#[derive(Debug, Clone, Copy)]
pub enum PointError<'a> {
    Syntax,
    Range(&'a str),
    InvalidLine(&'static str),
    Overflow,
    Underflow,
}

impl Point {
    pub fn parse(raw: &str) -> Result<Self, PointError<'_>> {
        let raw = raw.trim();
        let pair = match raw.strip_prefix('(') {
            Some(s) => s.strip_suffix(')').ok_or(PointError::Syntax)?,
            None => raw,
        };
        let (x, y) = pair.split_once(',').ok_or(PointError::Syntax)?;
        Ok(Self(coordinate(x.trim())?, coordinate(y.trim())?))
    }
}

fn coordinate(raw: &str) -> Result<f64, PointError<'_>> {
    let value = raw.parse::<f64>().map_err(|_| PointError::Syntax)?;
    if value.is_infinite() && !raw.trim_start_matches(['+', '-']).starts_with(['I', 'i']) {
        return Err(PointError::Range(raw));
    }
    if value == 0.0
        && raw
            .split(['E', 'e'])
            .next()
            .is_some_and(|m| m.bytes().any(|d| matches!(d, b'1'..=b'9')))
    {
        return Err(PointError::Range(raw));
    }
    Ok(value)
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{})", FloatText(self.0), FloatText(self.1))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Circle {
    pub center: Point,
    pub radius: f64,
}

impl Circle {
    pub fn parse(raw: &str) -> Result<Self, PointError<'_>> {
        let input = raw.trim();
        let body = if let Some(rest) = input.strip_prefix('<') {
            rest.strip_suffix('>').ok_or(PointError::Syntax)?
        } else if let Some(rest) = input.strip_prefix('(').filter(|s| s.trim_start().starts_with('(')) {
            rest.strip_suffix(')').ok_or(PointError::Syntax)?
        } else {
            input
        }.trim();
        let (point, radius) = if let Some((point, radius)) = body.split_once(')') {
            let point = point.strip_prefix('(').ok_or(PointError::Syntax)?;
            let radius = radius.trim_start();
            (point, radius.strip_prefix(',').unwrap_or(radius))
        } else {
            body.rsplit_once(',').ok_or(PointError::Syntax)?
        };
        let center = Point::parse(point)?;
        let radius = coordinate(radius.trim())?;
        if radius < 0.0 { return Err(PointError::Syntax); }
        Ok(Self { center, radius })
    }

    pub fn overlaps(self, other: Self) -> bool {
        let distance = (self.center.0 - other.center.0).hypot(self.center.1 - other.center.1);
        let limit = self.radius + other.radius;
        distance <= limit || distance - limit <= 1e-6
    }
}

impl fmt::Display for Circle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{},{}>", self.center, FloatText(self.radius))
    }
}

#[derive(Debug)]
pub enum Geometry {
    Segment([Point; 2]),
    Rect([Point; 2]),
    Path { closed: bool, points: Vec<Point> },
    Polygon(Vec<Point>),
}

impl Geometry {
    pub fn parse(raw: &str, ty: super::Oid) -> Result<Self, PointError<'_>> {
        use super::Oid;
        let mut body = raw.trim();
        let open = body.starts_with('[');
        if open {
            if !matches!(ty, Oid::LSEG | Oid::PATH) {
                return Err(PointError::Syntax);
            }
            body = body[1..]
                .strip_suffix(']')
                .ok_or(PointError::Syntax)?
                .trim();
        } else if let Some(inner) = body.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            if inner.trim_start().starts_with('(') || !inner.contains(')') {
                body = inner.trim();
            }
        }
        let mut points = Vec::new();
        if body.starts_with('(') {
            loop {
                let (pair, rest) = body
                    .strip_prefix('(')
                    .and_then(|s| s.split_once(')'))
                    .ok_or(PointError::Syntax)?;
                points.push(Point::parse(pair)?);
                if rest.trim().is_empty() {
                    break;
                }
                body = rest
                    .trim_start()
                    .strip_prefix(',')
                    .ok_or(PointError::Syntax)?
                    .trim_start();
            }
        } else {
            let mut parts = body.split(',');
            while let Some(x) = parts.next() {
                let y = parts.next().ok_or(PointError::Syntax)?;
                points.push(Point(coordinate(x.trim())?, coordinate(y.trim())?));
            }
        }
        match ty {
            Oid::LSEG => Ok(Self::Segment(
                points.try_into().map_err(|_| PointError::Syntax)?,
            )),
            Oid::BOX => {
                let &[Point(x, y), Point(u, v)] = points.as_slice() else {
                    return Err(PointError::Syntax);
                };
                Ok(Self::box_from_coords(x, y, u, v))
            }
            Oid::PATH => Ok(Self::Path {
                closed: !open,
                points,
            }),
            Oid::POLYGON => Ok(Self::Polygon(points)),
            _ => Err(PointError::Syntax),
        }
    }

    pub fn points(&self) -> &[Point] {
        match self {
            Self::Segment(points) | Self::Rect(points) => points,
            Self::Polygon(points) | Self::Path { points, .. } => points,
        }
    }

    fn box_from_coords(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        // PostgreSQL float8_gt orders NaN above all non-NaN coordinates.
        let (hi_x, lo_x) = if x2.is_nan() || x1 < x2 { (x2, x1) } else { (x1, x2) };
        let (hi_y, lo_y) = if y2.is_nan() || y1 < y2 { (y2, y1) } else { (y1, y2) };
        Self::Rect([Point(hi_x, hi_y), Point(lo_x, lo_y)])
    }

    pub fn from_box_binary(raw: &[u8]) -> Option<Self> {
        let ([x1, y1, x2, y2], []) = raw.as_chunks::<8>() else { return None };
        let [x1, y1, x2, y2] = [*x1, *y1, *x2, *y2].map(f64::from_be_bytes);
        Some(Self::box_from_coords(x1, y1, x2, y2))
    }
}

impl fmt::Display for Geometry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (left, right) = match self {
            Self::Segment(_) | Self::Path { closed: false, .. } => ("[", "]"),
            Self::Rect(_) => ("", ""),
            _ => ("(", ")"),
        };
        f.write_str(left)?;
        for (i, point) in self.points().iter().enumerate() {
            if i != 0 {
                f.write_str(",")?;
            }
            write!(f, "{point}")?;
        }
        f.write_str(right)
    }
}

/// An infinite line is stored as the three coefficients of Ax + By + C = 0.
/// Preserve the supplied scale in output, even when two lines are equal.
#[derive(Debug, Clone, Copy)]
pub struct Line([f64; 3]);

const EPSILON: f64 = 1e-6;

/// BOX stores the upper right corner first. Touching boundaries overlap.
pub(super) fn boxes_overlap([hi, lo]: [Point; 2], [other_hi, other_lo]: [Point; 2]) -> bool {
    lo.0 <= other_hi.0 + EPSILON && other_lo.0 <= hi.0 + EPSILON
        && lo.1 <= other_hi.1 + EPSILON && other_lo.1 <= hi.1 + EPSILON
}

fn equal(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= EPSILON
}

impl Line {
    pub fn coefficients(self) -> [f64; 3] {
        self.0
    }

    pub fn new([a, b, c]: [f64; 3]) -> Result<Self, &'static str> {
        if a.abs() <= EPSILON && b.abs() <= EPSILON {
            Err("invalid line specification: A and B cannot both be zero")
        } else {
            Ok(Self([a, b, c]))
        }
    }

    pub fn parse(input: &str) -> Result<Self, PointError<'_>> {
        if let Some(s) = input.trim().strip_prefix('{') {
            let mut parts = s.strip_suffix('}').ok_or(PointError::Syntax)?.split(',');
            let mut values = [0.0; 3];
            for v in &mut values {
                *v = coordinate(parts.next().ok_or(PointError::Syntax)?.trim())?;
            }
            if parts.next().is_some() {
                return Err(PointError::Syntax);
            }
            return Self::new(values).map_err(PointError::InvalidLine);
        }
        let Geometry::Segment([a, b]) = Geometry::parse(input, super::Oid::LSEG)? else {
            return Err(PointError::Syntax);
        };
        Self::through(a, b)
    }

    pub fn through(a: Point, b: Point) -> Result<Self, PointError<'static>> {
        if equal(a.0, b.0) {
            if equal(a.1, b.1) {
                return Err(PointError::InvalidLine(
                    "invalid line specification: must be two distinct points",
                ));
            }
            return Ok(Self([-1.0, 0.0, a.0]));
        }
        if equal(a.1, b.1) {
            return Ok(Self([0.0, -1.0, a.1]));
        }
        let dy = checked(a.1 - b.1, a.1, b.1)?;
        let dx = checked(a.0 - b.0, a.0, b.0)?;
        let m = checked(dy / dx, dy, dx)?;
        if m.is_infinite() {
            return Ok(Self([-1.0, 0.0, a.0]));
        }
        if m == 0.0 {
            if dy != 0.0 && dx.is_finite() {
                return Err(PointError::Underflow);
            }
            return Ok(Self([0.0, -1.0, a.1]));
        }
        let offset = product(m, a.0)?;
        let c = checked(a.1 - offset, a.1, offset)?;
        Ok(Self([m, -1.0, if c == 0.0 { 0.0 } else { c }]))
    }

    pub fn equivalent(self, other: Self) -> Result<bool, PointError<'static>> {
        if self.0.iter().chain(&other.0).any(|x| x.is_nan()) {
            return Ok(self
                .0
                .into_iter()
                .zip(other.0)
                .all(|(x, y)| x == y || x.is_nan() && y.is_nan()));
        }
        let i = usize::from(other.0[0].abs() <= EPSILON);
        let (a, b) = (self.0[i], other.0[i]);
        let ratio = checked(a / b, a, b)?;
        if ratio == 0.0 && a != 0.0 && b.is_finite() {
            return Err(PointError::Underflow);
        }
        for (x, y) in self.0.into_iter().zip(other.0) {
            if !equal(x, product(ratio, y)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn checked(result: f64, a: f64, b: f64) -> Result<f64, PointError<'static>> {
    if result.is_infinite() && a.is_finite() && b.is_finite() {
        Err(PointError::Overflow)
    } else {
        Ok(result)
    }
}

fn product(a: f64, b: f64) -> Result<f64, PointError<'static>> {
    let result = checked(a * b, a, b)?;
    if result == 0.0 && a != 0.0 && b != 0.0 {
        return Err(PointError::Underflow);
    }
    Ok(result)
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c] = self.0.map(FloatText);
        write!(f, "{{{a},{b},{c}}}")
    }
}
