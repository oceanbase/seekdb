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

//! Exact XY intersection for the component's points and axis-aligned envelopes.
//! Reject other shapes: intersecting bounding boxes alone do not prove intersection.

use spatial_covering::{Envelope, Geometry, Primitive};

fn extent(wkb: &[u8]) -> Option<Envelope> {
    let geometry = Geometry::from_wkb(wkb).ok()?;
    let e = geometry.envelope;
    match geometry.primitives.as_slice() {
        [Primitive::Point(_)] if geometry.is_point => Some(e),
        [Primitive::Polygon(rings)] if rings.len() == 1 => {
            let [a, b, c, d, end] = rings[0].as_slice() else {
                return None;
            };
            let vertical = a.x == b.x && b.y == c.y && c.x == d.x && d.y == a.y;
            let horizontal = a.y == b.y && b.x == c.x && c.y == d.y && d.x == a.x;
            (*a == *end && (vertical || horizontal)).then_some(e)
        }
        _ => None,
    }
}

pub(super) fn intersects(left: &[u8], right: &[u8]) -> Option<bool> {
    let a = extent(left)?;
    let b = extent(right)?;
    Some(a.min_x <= b.max_x && b.min_x <= a.max_x && a.min_y <= b.max_y && b.min_y <= a.max_y)
}
