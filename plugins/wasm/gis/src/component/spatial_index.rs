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

use super::Gis;
use super::exports::database::plugin::spatial_index::*;
use spatial_covering as native;

impl Guest for Gis {
    fn cover(
        wkb: Vec<u8>,
        srs: ReferenceSystem,
        kind: CoveringKind,
        distance_radians: f64,
    ) -> Result<Covering, CoveringError> {
        let projected_bounds = match srs {
            ReferenceSystem::Geographic => None,
            ReferenceSystem::Projected(b) => Some(native::Bounds {
                min_x: b.min_x,
                max_x: b.max_x,
                min_y: b.min_y,
                max_y: b.max_y,
            }),
        };
        let config = native::CoveringConfig {
            kind: match kind {
                CoveringKind::Index => native::CoveringKind::Index,
                CoveringKind::Query => native::CoveringKind::Query,
                CoveringKind::CoveredBy => native::CoveringKind::CoveredBy,
            },
            geographic: projected_bounds.is_none(),
            projected_bounds,
            distance_radians,
        };
        let covering = native::Geometry::from_wkb(&wkb)
            .and_then(|geom| native::cover_geometry(geom, config))
            .map_err(|err| match err {
                native::Error::InvalidWkb(_) => CoveringError::InvalidWkb,
                native::Error::InvalidArgument(_) => CoveringError::InvalidArgument,
                native::Error::Unsupported(_) => CoveringError::Unsupported,
                native::Error::Internal(_) => CoveringError::Internal,
            })?;
        let mbr = covering.mbr;
        Ok(Covering {
            cells: covering.cells,
            ancestors: covering.ancestors,
            ranges: covering
                .ranges
                .into_iter()
                .map(|range| CellRange {
                    start: range.start,
                    end: range.end,
                })
                .collect(),
            rectangle: Mbr {
                extent: Bounds {
                    min_x: mbr.x_min,
                    max_x: mbr.x_max,
                    min_y: mbr.y_min,
                    max_y: mbr.y_max,
                },
                is_point: mbr.is_point,
                geographic: mbr.geographic,
            },
        })
    }
}
