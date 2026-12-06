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

use std::{cmp::Ordering, ops::Range};

use sql_types::{collation, TextCollation};

use super::Cell;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnOrder {
    Signed,
    Binary,
    Utf8mb4GeneralCi,
}

/// Physical extrema in a bound and actual keys have different meanings.
/// Neither sentinel occupies a user value slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Datum<'key> {
    Minimum,
    Value(Cell<'key>),
    Maximum,
}

pub fn compare_datum(order: ColumnOrder, left: Datum<'_>, right: Datum<'_>) -> Option<Ordering> {
    use Datum::*;
    Some(match (left, right) {
        (Minimum, Minimum) | (Maximum, Maximum) | (Value(Cell::Null), Value(Cell::Null)) => {
            Ordering::Equal
        }
        (Minimum, _) | (_, Maximum) => Ordering::Less,
        (Maximum, _) | (_, Minimum) => Ordering::Greater,
        (Value(Cell::Null), _) => Ordering::Less,
        (_, Value(Cell::Null)) => Ordering::Greater,
        (Value(Cell::Signed(left)), Value(Cell::Signed(right))) if order == ColumnOrder::Signed => {
            left.cmp(&right)
        }
        (Value(Cell::Bytes(left)), Value(Cell::Bytes(right))) if order == ColumnOrder::Binary => {
            left.cmp(right)
        }
        (Value(Cell::Bytes(left)), Value(Cell::Bytes(right)))
            if order == ColumnOrder::Utf8mb4GeneralCi =>
        {
            collation::compare(TextCollation::Utf8mb4GeneralCi, left, right)
        }
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bound {
    Lower,
    Upper,
}

/// Return the requested insertion position in one pinned ordered node or block.
/// The caller hands out candidate keys at physical slots but does not choose the
/// next position. A failed key read ends the search without a location.
pub fn locate_bound<E>(
    slots: Range<usize>,
    bound: Bound,
    mut compare: impl FnMut(usize) -> Result<Ordering, E>,
) -> Result<usize, E> {
    let (mut first, mut last) = (slots.start, slots.end);
    while first < last {
        let probe = first + (last - first) / 2;
        let relation = compare(probe)?;
        if relation == Ordering::Less || (relation == Ordering::Equal && bound == Bound::Upper) {
            first = probe + 1;
        } else {
            last = probe;
        }
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_bracket_all_duplicates_and_the_empty_range() {
        let keys = [-7, 0, 0, 0, 4, 9];
        let bounds = |key: i64| {
            let lookup = |bound| {
                locate_bound(0..keys.len(), bound, |slot| {
                    Ok::<_, ()>(keys[slot].cmp(&key))
                })
                .unwrap()
            };
            lookup(Bound::Lower)..lookup(Bound::Upper)
        };
        assert_eq!(bounds(0), 1..4);
        assert_eq!(bounds(-8), 0..0);
        assert_eq!(bounds(-7), 0..1);
        assert_eq!(bounds(7), 5..5);
        assert_eq!(bounds(9), 5..6);
        assert_eq!(bounds(10), 6..6);
    }

    #[test]
    fn compares_collated_and_binary_bytes_independently() {
        let left = Datum::Value(Cell::Bytes("É ".as_bytes()));
        let right = Datum::Value(Cell::Bytes(b"e"));
        assert_eq!(
            compare_datum(ColumnOrder::Utf8mb4GeneralCi, left, right),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_datum(ColumnOrder::Binary, left, right),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_datum(ColumnOrder::Binary, left, Datum::Maximum),
            Some(Ordering::Less)
        );
    }
}
