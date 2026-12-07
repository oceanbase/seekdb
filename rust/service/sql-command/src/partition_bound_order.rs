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

use std::cmp::Ordering;

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    NewLayout,
    Append,
}

pub(crate) struct Column {
    pub comparable: bool,
    pub previous_maximum: bool,
    pub current_maximum: bool,
}

pub(crate) trait AdjacentBounds {
    fn width(&self) -> Option<usize>;
    fn column(&self, slot: usize) -> Column;
    fn compare_rows(&self) -> Ordering;
    fn compare_columns(&self, slot: usize) -> Ordering;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Width,
    IncompatibleTypes,
    NotIncreasing,
}

pub(crate) fn validate(mode: Mode, bounds: &impl AdjacentBounds) -> Result<(), Error> {
    let mut first_shared_maximum = None;
    if matches!(mode, Mode::NewLayout) {
        let width = bounds.width().ok_or(Error::Width)?;
        for slot in 0..width {
            let column = bounds.column(slot);
            if !column.comparable && !column.previous_maximum && !column.current_maximum {
                return Err(Error::IncompatibleTypes);
            }
            if column.previous_maximum && column.current_maximum {
                first_shared_maximum.get_or_insert(slot);
            }
        }
    }

    if bounds.compare_rows() != Ordering::Greater {
        return Err(Error::NotIncreasing);
    }
    // A shared MAXVALUE ends an equal prefix, even if later columns differ.
    if first_shared_maximum.is_some_and(|slot| {
        (0..slot).all(|column| bounds.compare_columns(column) == Ordering::Equal)
    }) {
        return Err(Error::NotIncreasing);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bounds<'a> {
        columns: &'a [(Column, Ordering)],
        width_matches: bool,
    }

    impl AdjacentBounds for Bounds<'_> {
        fn width(&self) -> Option<usize> {
            self.width_matches.then_some(self.columns.len())
        }

        fn column(&self, slot: usize) -> Column {
            let column = &self.columns[slot].0;
            Column {
                comparable: column.comparable,
                previous_maximum: column.previous_maximum,
                current_maximum: column.current_maximum,
            }
        }

        fn compare_rows(&self) -> Ordering {
            assert!(self.columns.iter().all(|(column, _)| column.comparable
                || column.previous_maximum
                || column.current_maximum));
            self.columns
                .iter()
                .map(|(_, order)| *order)
                .find(|&order| order != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        }

        fn compare_columns(&self, slot: usize) -> Ordering {
            self.columns[slot].1
        }
    }

    const NUMBER: Column = Column {
        comparable: true,
        previous_maximum: false,
        current_maximum: false,
    };
    const MAXIMUM: Column = Column {
        comparable: true,
        previous_maximum: true,
        current_maximum: true,
    };

    #[test]
    fn shared_maximum_terminates_the_equal_prefix_of_new_bounds() {
        let leading_maximum = Bounds {
            columns: &[(MAXIMUM, Ordering::Equal), (NUMBER, Ordering::Greater)],
            width_matches: true,
        };
        let trailing_maximum = Bounds {
            columns: &[(NUMBER, Ordering::Greater), (MAXIMUM, Ordering::Equal)],
            width_matches: true,
        };
        assert_eq!(
            validate(Mode::NewLayout, &leading_maximum),
            Err(Error::NotIncreasing)
        );
        assert_eq!(validate(Mode::NewLayout, &trailing_maximum), Ok(()));
        assert_eq!(validate(Mode::Append, &leading_maximum), Ok(()));
    }

    #[test]
    fn checks_all_column_types_before_comparing_the_rows() {
        let mismatched = Column {
            comparable: false,
            ..NUMBER
        };
        let bounds = Bounds {
            columns: &[(NUMBER, Ordering::Greater), (mismatched, Ordering::Equal)],
            width_matches: true,
        };
        assert_eq!(
            validate(Mode::NewLayout, &bounds),
            Err(Error::IncompatibleTypes)
        );
    }
}
