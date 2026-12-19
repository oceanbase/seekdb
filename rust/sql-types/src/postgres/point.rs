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
                let [Point(x, y), Point(u, v)] = points.as_slice() else {
                    return Err(PointError::Syntax);
                };
                let (x1, x2) = if x < u { (*u, *x) } else { (*x, *u) };
                let (y1, y2) = if y < v { (*v, *y) } else { (*y, *v) };
                Ok(Self::Rect([Point(x1, y1), Point(x2, y2)]))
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
