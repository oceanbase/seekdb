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

pub(super) fn point(x: Option<f64>, y: Option<f64>) -> Option<[u8; 21]> {
    let (x, y) = (x?, y?);
    let mut wkb = [0; 21];
    wkb[0] = 1; // little endian
    wkb[1..5].copy_from_slice(&1u32.to_le_bytes()); // OGC Point
    wkb[5..13].copy_from_slice(&x.to_le_bytes());
    wkb[13..].copy_from_slice(&y.to_le_bytes());
    Some(wkb)
}

pub(super) fn point_z(x: Option<f64>, y: Option<f64>, z: Option<f64>) -> Option<[u8; 29]> {
    let xy = point(x, y)?;
    let mut wkb = [0; 29];
    wkb[..21].copy_from_slice(&xy);
    wkb[1..5].copy_from_slice(&1001u32.to_le_bytes()); // ISO WKB Point Z
    wkb[21..].copy_from_slice(&z?.to_le_bytes());
    Some(wkb)
}

#[cfg(test)]
mod tests {
    use super::{point, point_z};

    #[test]
    fn emits_iso_point_z_and_propagates_missing_z() {
        let wkb = point_z(Some(2.5), Some(-1.0), Some(-0.0)).unwrap();
        assert_eq!(wkb[..5], [1, 0xe9, 3, 0, 0]);
        assert_eq!(wkb[5..13], 2.5f64.to_le_bytes());
        assert_eq!(wkb[13..21], (-1.0f64).to_le_bytes());
        assert_eq!(wkb[21..], (-0.0f64).to_le_bytes());
        assert_eq!(point_z(Some(1.0), Some(0.0), None), None);
    }

    #[test]
    fn emits_little_endian_point_preserving_coordinate_bits() {
        assert_eq!(
            point(Some(-0.0), Some(3.5)),
            Some([
                1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 0, 0, 0, 0, 0, 0, 12, 64,
            ])
        );
    }

    #[test]
    fn propagates_null_from_either_coordinate() {
        assert_eq!(point(None, Some(1.0)), None);
        assert_eq!(point(Some(2.0), None), None);
    }
}
