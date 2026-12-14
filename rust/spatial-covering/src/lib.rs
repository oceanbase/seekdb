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

//! Native spatial covering, cell hierarchy, and MBR semantics backed by s2rst.

mod bounds;
mod covering;
mod geometry;

pub use bounds::{MbrRelation, filter as filter_mbr};
pub use covering::{
    CellRange, Covering, CoveringConfig, CoveringKind, OUT_OF_BOUNDS_CELL_ID, cover_geometry,
    cover_swkb,
};
pub use geometry::{Bounds, Coordinate, Envelope, Geometry, Primitive};
use s2rst::s2::{LatLng, Rect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mbr {
    pub x_min: f64,
    pub x_max: f64,
    pub y_min: f64,
    pub y_max: f64,
    pub is_point: bool,
    pub geographic: bool,
}

impl Mbr {
    pub fn empty() -> Self {
        Self {
            x_min: f64::NAN,
            x_max: f64::NAN,
            y_min: f64::NAN,
            y_max: f64::NAN,
            is_point: false,
            geographic: false,
        }
    }

    pub fn is_empty(self) -> bool {
        self.x_min.is_nan() && self.x_max.is_nan() && self.y_min.is_nan() && self.y_max.is_nan()
    }

    fn to_rect(self) -> Rect {
        let lo = LatLng::from_degrees(self.y_min, self.x_min);
        let hi = LatLng::from_degrees(self.y_max, self.x_max);
        Rect::new(
            s2rst::r1::Interval::new(lo.lat.radians(), hi.lat.radians()),
            s2rst::s1::Interval::new(lo.lng.radians(), hi.lng.radians()),
        )
    }

    fn from_envelope(envelope: Envelope, is_point: bool, geographic: bool) -> Self {
        Self {
            x_min: envelope.min_x,
            x_max: envelope.max_x,
            y_min: envelope.min_y,
            y_max: envelope.max_y,
            is_point,
            geographic,
        }
    }

    fn from_rect(rect: Rect, is_point: bool, geographic: bool) -> Self {
        if rect.is_empty() {
            return Self {
                is_point,
                geographic,
                ..Self::empty()
            };
        }
        Self {
            x_min: rect.lo().lng.degrees(),
            x_max: rect.hi().lng.degrees(),
            y_min: rect.lo().lat.degrees(),
            y_max: rect.hi().lat.degrees(),
            is_point,
            geographic,
        }
    }
}

impl Default for Mbr {
    fn default() -> Self {
        Self::empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidWkb(&'static str),
    InvalidArgument(&'static str),
    Unsupported(&'static str),
    Internal(&'static str),
}

impl Error {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidWkb(message)
            | Self::InvalidArgument(message)
            | Self::Unsupported(message)
            | Self::Internal(message) => message,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests;
