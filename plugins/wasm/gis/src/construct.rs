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

//! Typed, batched SQL geometry constructors.
use crate::{
    envelope::envelope,
    point::{point, point_z},
};

#[derive(Debug, PartialEq)]
pub(super) enum Error {
    UnknownFunction,
    InvalidArguments,
    BatchTooLarge,
}

pub(super) fn batch(
    id: u32,
    rows: usize,
    columns: &[&[Option<f64>]],
) -> Result<Vec<Option<Vec<u8>>>, Error> {
    if rows > 4096 {
        return Err(Error::BatchTooLarge);
    }
    if columns.iter().any(|column| column.len() != rows) {
        return Err(Error::InvalidArguments);
    }
    // Strict rows short-circuit before coordinate validation, even in mixed batches.
    if (0..rows).any(|i| {
        columns.iter().all(|c| c[i].is_some())
            && columns.iter().any(|c| c[i].is_some_and(|v| !v.is_finite()))
    }) {
        return Err(Error::InvalidArguments);
    }
    match (id, columns) {
        (1 | 2, [x, y]) => Ok((0..rows)
            .map(|i| point(x[i], y[i]).map(Vec::from))
            .collect()),
        (3, [x, y, z]) => Ok((0..rows)
            .map(|i| point_z(x[i], y[i], z[i]).map(Vec::from))
            .collect()),
        (4, [xmin, ymin, xmax, ymax]) => Ok((0..rows)
            .map(|i| envelope(xmin[i], ymin[i], xmax[i], ymax[i]).map(Vec::from))
            .collect()),
        (1..=4, _) => Err(Error::InvalidArguments),
        _ => Err(Error::UnknownFunction),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_rows_retain_positions_and_overloads_have_distinct_shapes() {
        let x = [None, Some(2.0)];
        let y = [Some(1.0), Some(3.0)];
        for (id, args, size) in [
            (1, vec![&x[..], &y[..]], 21),
            (2, vec![&x[..], &y[..]], 21),
            (3, vec![&x[..], &y[..], &x[..]], 29),
            (4, vec![&x[..], &y[..], &x[..], &y[..]], 93),
        ] {
            let rows = batch(id, 2, &args).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0], None);
            assert_eq!(rows[1].as_ref().unwrap().len(), size);
        }
    }

    #[test]
    fn strict_rows_skip_invalid_coordinates_only_when_null() {
        let x = [Some(f64::INFINITY), Some(3.0)];
        let y = [None, Some(4.0)];
        let values = batch(1, 2, &[&x, &y]).unwrap();
        assert_eq!(values[0], None);
        assert_eq!(
            values[1].as_deref(),
            point(Some(3.0), Some(4.0)).as_ref().map(|v| &v[..])
        );
        assert_eq!(batch(1, 2, &[&x, &x]), Err(Error::InvalidArguments));
    }

    #[test]
    fn rejects_mismatched_shapes_and_accepts_empty_batches() {
        assert_eq!(batch(4, 0, &[&[][..]; 4]), Ok(vec![]));
        assert_eq!(batch(3, 0, &[&[][..]; 2]), Err(Error::InvalidArguments));
        assert_eq!(
            batch(1, 1, &[&[Some(1.0)], &[]]),
            Err(Error::InvalidArguments)
        );
        assert_eq!(batch(256, 0, &[]), Err(Error::UnknownFunction));
        assert_eq!(batch(1, 4097, &[]), Err(Error::BatchTooLarge));
    }
}
