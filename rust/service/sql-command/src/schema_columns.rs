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

#[derive(Default)]
pub(crate) struct ColumnCounts {
    pub rowkey: i64,
    pub index: i64,
    pub partition: i64,
    pub subpartition: i64,
}

pub(crate) struct Layout {
    pub base_valid: bool,
    pub view: bool,
    pub virtual_table: bool,
    pub internal_width_limits: bool,
    pub index_table: bool,
    pub virtual_columns_unstored: bool,
    pub storage_index: bool,
    pub column_array_present: bool,
    pub counts: ColumnCounts,
    pub max_index_columns: i64,
    pub max_partition_columns: i64,
    pub max_used_column_id: u64,
    pub max_temporary_column_id: u64,
    pub varchar_limit: i64,
    pub fulltext_word_bytes: i64,
    pub lob_inrow_bytes: i64,
    pub user_row_bytes: i64,
    pub user_rowkey_bytes: i64,
    pub internal_rowkey_bytes: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum ColumnType {
    Varchar,
    Lob { maximum: i64 },
    Other,
}

#[derive(Clone, Copy)]
pub(crate) struct Column {
    pub id: u64,
    pub rowkey_position: bool,
    pub rowkey: bool,
    pub indexed: bool,
    pub user_index_key: bool,
    pub partition_key: bool,
    pub subpartition_key: bool,
    pub hidden: bool,
    pub shadow: bool,
    pub stored: bool,
    pub fulltext: bool,
    pub declared_length: i64,
    pub column_type: ColumnType,
}

pub(crate) trait Reader {
    type Error;

    fn column(&self, slot: usize) -> Option<Column>;
    fn varchar_bytes(&self, slot: usize) -> Result<i64, Self::Error>;
    fn warn_column_id(&self, slot: usize);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Invalid {
    BaseSchema,
    RowkeyCount,
    NoPrimaryKey,
    IndexCount,
    PartitionCount,
    MissingColumnArray,
    MissingColumn,
    ColumnId,
    VarcharLength,
    LobLength { maximum: i64 },
    RowWidth { bytes: i64, limit: i64 },
    RowkeyWidth { bytes: i64, limit: i64 },
    RowkeyMismatch { actual: i64 },
    IndexMismatch { actual: i64 },
    PartitionMismatch { actual: i64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Read(E),
    Invalid { slot: usize, reason: Invalid },
}

fn validate_header(layout: &Layout) -> Result<(), Invalid> {
    if layout.virtual_table && layout.counts.rowkey < 0 {
        Err(Invalid::RowkeyCount)
    } else if !layout.virtual_table && layout.counts.rowkey < 1 {
        Err(Invalid::NoPrimaryKey)
    } else if !(0..=layout.max_index_columns).contains(&layout.counts.index) {
        Err(Invalid::IndexCount)
    } else if layout.counts.partition > layout.max_partition_columns {
        Err(Invalid::PartitionCount)
    } else if !layout.column_array_present {
        Err(Invalid::MissingColumnArray)
    } else {
        Ok(())
    }
}

pub(crate) fn validate<R: Reader>(
    reader: &R,
    layout: &Layout,
    count: usize,
    count_varchar_bytes: bool,
) -> Result<(), Error<R::Error>> {
    let header_error = |reason| Error::Invalid { slot: 0, reason };
    if !layout.base_valid {
        return Err(header_error(Invalid::BaseSchema));
    }
    if layout.view {
        return Ok(());
    }
    validate_header(layout).map_err(header_error)?;

    let mut observed = ColumnCounts::default();
    let mut row_bytes = 0i64;
    let mut rowkey_bytes = 0i64;

    for slot in 0..count {
        let invalid = |reason| Error::Invalid { slot, reason };
        let column = reader.column(slot).ok_or_else(|| invalid(Invalid::MissingColumn))?;
        observed.rowkey += i64::from(column.rowkey_position);
        observed.index += i64::from(column.indexed);
        observed.partition += i64::from(column.partition_key);
        observed.subpartition += i64::from(column.subpartition_key);

        let mut invalid_id = false;
        if column.id > layout.max_used_column_id {
            if column.rowkey_position && column.id <= layout.max_temporary_column_id {
                reader.warn_column_id(slot);
                invalid_id = true;
            }
            if column.indexed {
                reader.warn_column_id(slot);
                invalid_id = true;
            }
        }
        if !layout.virtual_columns_unstored || column.stored {
            if layout.storage_index && column.fulltext {
                row_bytes = row_bytes.saturating_add(layout.fulltext_word_bytes);
            } else {
                match column.column_type {
                    ColumnType::Varchar => {
                        if column.declared_length > layout.varchar_limit {
                            return Err(invalid(Invalid::VarcharLength));
                        }
                        // The legacy byte measurement replaced the pending column ID status.
                        let width = if count_varchar_bytes {
                            let width = reader.varchar_bytes(slot).map_err(Error::Read)?;
                            invalid_id = false;
                            width
                        } else {
                            column.declared_length
                        };
                        row_bytes = row_bytes.saturating_add(width);
                        if column.rowkey && !column.hidden && (!layout.index_table || column.user_index_key) {
                            rowkey_bytes = rowkey_bytes.saturating_add(width);
                        }
                    }
                    ColumnType::Lob { maximum } => {
                        if column.declared_length > maximum {
                            return Err(invalid(Invalid::LobLength { maximum }));
                        }
                        if !column.shadow {
                            row_bytes = row_bytes.saturating_add(column.declared_length.min(layout.lob_inrow_bytes));
                        }
                    }
                    ColumnType::Other => (),
                }
            }
        }
        if invalid_id {
            return Err(invalid(Invalid::ColumnId));
        }
    }

    let (row_limit, rowkey_limit) = if layout.internal_width_limits {
        (i64::MAX, layout.internal_rowkey_bytes)
    } else {
        (layout.user_row_bytes, layout.user_rowkey_bytes)
    };
    let reason = if row_bytes > row_limit {
        Invalid::RowWidth { bytes: row_bytes, limit: row_limit }
    } else if rowkey_bytes > rowkey_limit {
        Invalid::RowkeyWidth { bytes: rowkey_bytes, limit: rowkey_limit }
    } else if observed.rowkey != layout.counts.rowkey {
        Invalid::RowkeyMismatch { actual: observed.rowkey }
    } else if observed.index != layout.counts.index {
        Invalid::IndexMismatch { actual: observed.index }
    } else if observed.partition != layout.counts.partition || observed.subpartition != layout.counts.subpartition {
        Invalid::PartitionMismatch { actual: observed.partition }
    } else {
        return Ok(());
    };
    Err(Error::Invalid { slot: count.saturating_sub(1), reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Catalog {
        column: Column,
        width: Result<i64, &'static str>,
    }

    impl Reader for Catalog {
        type Error = &'static str;

        fn column(&self, slot: usize) -> Option<Column> {
            assert_eq!(slot, 0);
            Some(self.column)
        }

        fn varchar_bytes(&self, slot: usize) -> Result<i64, Self::Error> {
            assert_eq!(slot, 0);
            self.width
        }

        fn warn_column_id(&self, slot: usize) {
            assert_eq!(slot, 0);
        }
    }

    fn catalog() -> Catalog {
        Catalog {
            column: Column {
                id: 16,
                rowkey_position: true,
                rowkey: true,
                indexed: false,
                user_index_key: false,
                partition_key: false,
                subpartition_key: false,
                hidden: false,
                shadow: false,
                stored: true,
                fulltext: false,
                declared_length: 6,
                column_type: ColumnType::Varchar,
            },
            width: Ok(24),
        }
    }

    fn layout() -> Layout {
        Layout {
            base_valid: true,
            view: false,
            virtual_table: false,
            internal_width_limits: false,
            index_table: false,
            virtual_columns_unstored: true,
            storage_index: false,
            column_array_present: true,
            counts: ColumnCounts { rowkey: 1, ..ColumnCounts::default() },
            max_index_columns: 32,
            max_partition_columns: 16,
            max_used_column_id: 16,
            max_temporary_column_id: u64::MAX - 1,
            varchar_limit: 40,
            fulltext_word_bytes: 40,
            lob_inrow_bytes: 32,
            user_row_bytes: 20,
            user_rowkey_bytes: 15,
            internal_rowkey_bytes: 50,
        }
    }

    #[test]
    fn byte_measurement_replaces_the_pending_column_id_status() {
        let mut catalog = catalog();
        catalog.column.id += 1;
        catalog.width = Err("unreadable width");
        assert_eq!(validate(&catalog, &layout(), 2, true), Err(Error::Read("unreadable width")));
        assert_eq!(
            validate(&catalog, &layout(), 2, false),
            Err(Error::Invalid { slot: 0, reason: Invalid::ColumnId }),
        );
        catalog.width = Ok(6);
        assert_eq!(validate(&catalog, &layout(), 1, true), Ok(()));
    }

    #[test]
    fn width_check_precedes_key_width_and_count_checks() {
        let catalog = catalog();
        let mut layout = layout();
        layout.counts.partition = 1;
        assert_eq!(
            validate(&catalog, &layout, 1, true),
            Err(Error::Invalid { slot: 0, reason: Invalid::RowWidth { bytes: 24, limit: 20 } }),
        );
        assert_eq!(
            validate(&catalog, &layout, 1, false),
            Err(Error::Invalid { slot: 0, reason: Invalid::PartitionMismatch { actual: 0 } }),
        );
    }
}
