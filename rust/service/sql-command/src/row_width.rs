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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Add,
    Replace,
    Complete,
}

pub(crate) struct TableLayout {
    pub view: bool,
    pub virtual_columns_unstored: bool,
    pub storage_index: bool,
    pub internal_table: bool,
    pub user_limit: i64,
    pub fulltext_word_bytes: i64,
    pub lob_rowkey_bytes: i64,
    pub lob_inrow_threshold: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct Column {
    pub stored: bool,
    pub fulltext: bool,
    pub variable_width: bool,
    pub rowkey: bool,
    pub string_lob: bool,
    pub lob_storage: bool,
}

pub(crate) trait Reader {
    type Error;

    fn column(&self, slot: usize) -> Result<Column, Self::Error>;
    fn byte_length(&self, slot: usize, for_change: bool) -> Result<i64, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Read(E),
    TooWide { row: i64, rowkey: i64 },
}

pub(crate) fn validate<R: Reader>(
    reader: &R,
    check: Check,
    layout: TableLayout,
    count: usize,
) -> Result<(), Error<R::Error>> {
    let complete = check == Check::Complete;
    if complete && layout.view {
        return Ok(());
    }

    let add_column = check == Check::Add;
    let limit = if layout.internal_table {
        i64::MAX
    } else {
        layout.user_limit
    };
    let mut row = 0i64;
    let mut rowkey = 0i64;
    let mut lob_rowkey = false;
    for slot in 0..count + usize::from(add_column) {
        let column = reader.column(slot).map_err(Error::Read)?;
        let width = if layout.virtual_columns_unstored && !column.stored {
            0
        } else if layout.storage_index && column.fulltext {
            layout.fulltext_word_bytes
        } else if complete {
            let width = reader.byte_length(slot, false).map_err(Error::Read)?;
            if column.lob_storage {
                width.min(layout.lob_inrow_threshold)
            } else {
                width
            }
        } else if column.variable_width || (add_column && slot == count) {
            reader.byte_length(slot, true).map_err(Error::Read)?
        } else {
            0
        };

        if !complete && column.rowkey {
            if column.string_lob {
                lob_rowkey = true;
            } else {
                rowkey = rowkey.saturating_add(width);
            }
        } else {
            row = row.saturating_add(width);
        }
        if complete && row > limit {
            return Err(Error::TooWide { row, rowkey });
        }
    }

    if lob_rowkey {
        rowkey = layout.lob_rowkey_bytes;
    }
    if row.saturating_add(rowkey) > limit {
        return Err(Error::TooWide { row, rowkey });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Columns([Option<(Column, i64, i64)>; 2]);

    impl Reader for Columns {
        type Error = ();

        fn column(&self, slot: usize) -> Result<Column, ()> {
            let (column, ..) = self.0[slot].as_ref().ok_or(())?;
            Ok(*column)
        }

        fn byte_length(&self, slot: usize, for_change: bool) -> Result<i64, ()> {
            let (_, change, complete) = self.0[slot].as_ref().ok_or(())?;
            Ok(if for_change { *change } else { *complete })
        }
    }

    fn variable_column() -> Column {
        Column {
            stored: true,
            fulltext: false,
            variable_width: true,
            rowkey: false,
            string_lob: false,
            lob_storage: false,
        }
    }

    fn layout() -> TableLayout {
        TableLayout {
            view: false,
            virtual_columns_unstored: true,
            storage_index: false,
            internal_table: false,
            user_limit: 100,
            fulltext_word_bytes: 40,
            lob_rowkey_bytes: 50,
            lob_inrow_threshold: 10,
        }
    }

    #[test]
    fn complete_and_change_checks_stop_at_different_points() {
        let columns = Columns([Some((variable_column(), 101, 101)), None]);
        assert_eq!(
            validate(&columns, Check::Complete, layout(), 2),
            Err(Error::TooWide { row: 101, rowkey: 0 }),
        );
        assert_eq!(validate(&columns, Check::Replace, layout(), 2), Err(Error::Read(())));
    }

    #[test]
    fn complete_and_change_checks_account_for_lob_differently() {
        let lob_key = Column {
            rowkey: true,
            string_lob: true,
            lob_storage: true,
            ..variable_column()
        };
        let columns = Columns([Some((variable_column(), 60, 60)), Some((lob_key, 5, 200))]);
        assert_eq!(validate(&columns, Check::Complete, layout(), 2), Ok(()));
        assert_eq!(
            validate(&columns, Check::Add, layout(), 1),
            Err(Error::TooWide { row: 60, rowkey: 50 }),
        );
    }
}
