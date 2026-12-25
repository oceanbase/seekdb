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

//! Fixed-size fields precede the row locator in exclusion index entries.
use super::range::timestamp;
use super::{Circle, Geometry, Int4Range, Oid, Point};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExclusionOperator {
    Equal,
    Overlaps,
    Adjacent,
    TimestampOverlap,
    CircleOverlap,
    BoxOverlap,
}

impl ExclusionOperator {
    pub fn from_oid(oid: super::Oid) -> Option<Self> {
        match oid.0 {
            500 => Some(Self::BoxOverlap),
            1513 => Some(Self::CircleOverlap),
            3882 => Some(Self::Equal),
            3888 => Some(Self::Overlaps),
            3897 => Some(Self::Adjacent),
            _ => None,
        }
    }

    pub fn oid(self) -> super::Oid {
        super::Oid(match self {
            Self::BoxOverlap => 500,
            Self::CircleOverlap => 1513,
            Self::Equal => 3882,
            Self::Overlaps | Self::TimestampOverlap => 3888,
            Self::Adjacent => 3897,
        })
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::Overlaps | Self::TimestampOverlap | Self::BoxOverlap | Self::CircleOverlap => "&&",
            Self::Adjacent => "-|-",
        }
    }
}

/// Up to 32 keys. Keep the operator type intact for each field.
/// The catalog stores the original operator OIDs in pg_constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExclusionOps {
    fields: [ExclusionOperator; 32],
    count: u8,
}

impl ExclusionOps {
    pub fn new(ops: &[ExclusionOperator]) -> Option<Self> {
        if ops.is_empty() || ops.len() > 32 {
            return None;
        }
        let mut fields = [ExclusionOperator::Equal; 32];
        fields[..ops.len()].copy_from_slice(ops);
        Some(Self { fields, count: ops.len() as u8 })
    }

    pub fn operators(self) -> impl Iterator<Item = ExclusionOperator> {
        self.fields.into_iter().take(self.key_count())
    }

    pub fn key_count(self) -> usize {
        usize::from(self.count)
    }

    pub fn split_key(self, key: &[u8]) -> Option<(&[u8], &[u8])> {
        let size = self.operators().map(ExclusionOperator::width).sum();
        key.split_at_checked(size)
    }

    pub fn decode(self, mut key: &[u8]) -> Option<Vec<String>> {
        self.operators().map(|op| {
            let (field, rest) = key.split_at_checked(op.width())?;
            key = rest;
            Some(match op {
                ExclusionOperator::BoxOverlap => Geometry::Rect(rectangle(field)?).to_string(),
                ExclusionOperator::CircleOverlap => circle(field)?.to_string(),
                ExclusionOperator::TimestampOverlap => timestamp::display(timestamp::read(field)?,super::DateStyle::Iso)?,
                _ => Int4Range::read_key(field)?.to_string(),
            })
        }).collect()
    }

    pub fn conflicts(self, mut left: &[u8], mut right: &[u8]) -> Option<bool> {
        for op in self.operators() {
            let (a, l) = left.split_at_checked(op.width())?;
            let (b, r) = right.split_at_checked(op.width())?;
            left = l;
            right = r;
            let conflict = match op {
                ExclusionOperator::BoxOverlap => super::point::boxes_overlap(rectangle(a)?, rectangle(b)?),
                ExclusionOperator::CircleOverlap => circle(a)?.overlaps(circle(b)?),
                ExclusionOperator::Equal => Int4Range::read_key(a)? == Int4Range::read_key(b)?,
                ExclusionOperator::TimestampOverlap => timestamp::read(a)?.overlaps(&timestamp::read(b)?),
                ExclusionOperator::Overlaps => Int4Range::read_key(a)?.overlaps(Int4Range::read_key(b)?),
                ExclusionOperator::Adjacent => Int4Range::read_key(a)?.adjacent(Int4Range::read_key(b)?),
            };
            if !conflict { return Some(false); }
        }
        Some(true)
    }
}

impl ExclusionOperator {
    pub fn input_type(self) -> Oid {
        match self {
            Self::BoxOverlap => Oid::BOX,
            Self::CircleOverlap => Oid::CIRCLE,
            Self::TimestampOverlap => Oid::TS_RANGE,
            _ => Oid::INT4_RANGE,
        }
    }

    fn width(self) -> usize {
        match self { Self::BoxOverlap => 32, Self::CircleOverlap => 24, _ => 17 }
    }

    pub fn append(self, key: &mut Vec<u8>, value: &[u8]) -> Option<()> {
        match self {
            Self::BoxOverlap => {
                let Geometry::Rect(corners) = Geometry::parse(std::str::from_utf8(value).ok()?, Oid::BOX).ok()?
                    else { return None };
                for Point(x, y) in corners {
                    key.extend_from_slice(&x.to_be_bytes());
                    key.extend_from_slice(&y.to_be_bytes());
                }
            }
            Self::CircleOverlap => {
                let disk = Circle::parse(std::str::from_utf8(value).ok()?).ok()?;
                for v in [disk.center.0, disk.center.1, disk.radius] {
                    key.extend_from_slice(&v.to_be_bytes());
                }
            }
            Self::TimestampOverlap => timestamp::append(key,value)?,
            _ => Int4Range::from_bytes(value)?.append_key(key),
        }
        Some(())
    }
}

fn rectangle(field: &[u8]) -> Option<[Point; 2]> {
    let mut parts = field.chunks_exact(8);
    let mut next = || Some(f64::from_be_bytes(parts.next()?.try_into().ok()?));
    Some([Point(next()?, next()?), Point(next()?, next()?)])
}

fn circle(field: &[u8]) -> Option<Circle> {
    let mut parts = field.chunks_exact(8);
    let mut next = || Some(f64::from_be_bytes(parts.next()?.try_into().ok()?));
    Some(Circle { center: Point(next()?, next()?), radius: next()? })
}
