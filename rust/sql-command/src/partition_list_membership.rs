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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E = ()> {
    Unexpected,
    IncompatibleTypes,
    Duplicate,
    DefaultNotLast,
    AppendAfterDefault,
    Storage(E),
}

pub(crate) fn validate_default(
    group: usize,
    group_count: usize,
    width: usize,
) -> Result<(), Error> {
    if group.checked_add(1) != Some(group_count) {
        Err(Error::DefaultNotLast)
    } else if width != 1 {
        Err(Error::Duplicate)
    } else {
        Ok(())
    }
}

pub(crate) fn validate_new_row(
    groups: impl IntoIterator<Item = Result<bool, Error>>,
) -> Result<(), Error> {
    let mut duplicate = false;
    // A match stops the physical search within that group. A later group can
    // still report a width or type error before the duplicate is diagnosed.
    for group in groups {
        duplicate |= group?;
    }
    if duplicate {
        Err(Error::Duplicate)
    } else {
        Ok(())
    }
}

pub(crate) struct ExistingRow {
    pub width: usize,
    pub starts_with_maximum: bool,
}

pub(crate) trait AppendRows {
    type StorageError;

    fn group_count(&self, proposed: bool) -> usize;
    fn row_count(&self, proposed: bool, group: usize) -> Option<usize>;
    fn existing_row(&self, group: usize, row: usize) -> ExistingRow;
    fn remember_existing(&mut self, group: usize, row: usize) -> Result<(), Self::StorageError>;
    fn contains_proposed(&self, group: usize, row: usize) -> bool;
}

pub(crate) fn validate_append<T: AppendRows>(
    rows: &mut T,
    subpartition: bool,
) -> Result<(), Error<T::StorageError>> {
    for group in 0..rows.group_count(false) {
        for row in 0..rows.row_count(false, group).ok_or(Error::Unexpected)? {
            let existing = rows.existing_row(group, row);
            if existing.starts_with_maximum && (!subpartition || existing.width == 1) {
                return Err(Error::AppendAfterDefault);
            }
            rows.remember_existing(group, row).map_err(Error::Storage)?;
        }
    }
    for group in 0..rows.group_count(true) {
        for row in 0..rows.row_count(true, group).ok_or(Error::Unexpected)? {
            if rows.contains_proposed(group, row) {
                return Err(Error::Duplicate);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_group_type_error_precedes_an_earlier_duplicate() {
        assert_eq!(
            validate_new_row([Ok(true), Ok(false)]),
            Err(Error::Duplicate)
        );
        assert_eq!(
            validate_new_row([Ok(true), Err(Error::IncompatibleTypes)]),
            Err(Error::IncompatibleTypes)
        );
    }

    #[test]
    fn default_position_precedes_tuple_width() {
        assert_eq!(validate_default(0, 2, 2), Err(Error::DefaultNotLast));
        assert_eq!(validate_default(1, 2, 2), Err(Error::Duplicate));
        assert_eq!(validate_default(1, 2, 1), Ok(()));
    }
}
