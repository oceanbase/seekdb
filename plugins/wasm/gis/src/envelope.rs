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

//! OGC polygon payload for the four-coordinate ST_MakeEnvelope overload.
pub(super) fn envelope(
    xmin: Option<f64>,
    ymin: Option<f64>,
    xmax: Option<f64>,
    ymax: Option<f64>,
) -> Option<[u8; 93]> {
    let (xmin, ymin, xmax, ymax) = (xmin?, ymin?, xmax?, ymax?);
    let mut wkb = [0u8; 93];
    wkb[0] = 1;
    wkb[1..5].copy_from_slice(&3u32.to_le_bytes());
    wkb[5..9].copy_from_slice(&1u32.to_le_bytes());
    wkb[9..13].copy_from_slice(&5u32.to_le_bytes());
    let ring = [xmin, ymin, xmin, ymax, xmax, ymax, xmax, ymin, xmin, ymin];
    for (coordinate, out) in ring.into_iter().zip(wkb[13..].as_chunks_mut::<8>().0) {
        out.copy_from_slice(&coordinate.to_le_bytes());
    }
    Some(wkb)
}

#[cfg(test)]
mod tests {
    use super::envelope;

    #[test]
    fn preserves_corner_order_including_reversed_bounds() {
        let wkb = envelope(Some(4.0), Some(-3.0), Some(1.0), Some(2.0)).unwrap();
        assert_eq!(&wkb[..13], &[1, 3, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]);
        let ordinates: Vec<_> = wkb[13..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| f64::from_le_bytes(*b))
            .collect();
        assert_eq!(
            ordinates,
            [4.0, -3.0, 4.0, 2.0, 1.0, 2.0, 1.0, -3.0, 4.0, -3.0]
        );
    }

    #[test]
    fn null_corner_yields_null_polygon() {
        assert!(envelope(Some(0.0), None, Some(1.0), Some(2.0)).is_none());
    }
}
