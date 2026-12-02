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

use crate::table_creation::TableElementEffect;

pub(crate) struct Limits {
    pub indexes: usize,
    pub storage: StorageLimits,
}

pub(crate) struct StorageLimits {
    pub row_bytes: i64,
    pub varchar_bytes: i64,
    pub lob_handle_bytes: i64,
    pub key_bytes: i64,
}

pub(crate) struct Pass {
    pub heap: bool,
    pub query_columns: bool,
    pub has_primary_key: bool,
}

pub(crate) struct Column {
    pub id: u64,
    pub width: ColumnWidth,
    pub string_key: bool,
    pub inline_primary: bool,
    pub explicit_null: bool,
    pub unique: bool,
    pub auto_increment: bool,
    pub timestamp: bool,
    pub visible: bool,
}

pub(crate) struct ColumnWidth {
    pub bytes: i64,
    pub varchar: bool,
    pub lob_max: Option<i64>,
}

impl ColumnWidth {
    fn checked_bytes(&self, varchar_limit: i64) -> Result<i64, i64> {
        if self.varchar && self.bytes > varchar_limit {
            return Err(varchar_limit);
        }
        if let Some(max) = self.lob_max {
            if self.bytes > max {
                return Err(max);
            }
        }
        Ok(self.bytes)
    }
}

pub(crate) enum StorageKey {
    Data,
    RowKey,
    LobRowKey,
}

pub(crate) struct StorageColumn {
    pub width: ColumnWidth,
    pub collection_default: Option<i64>,
    pub key: StorageKey,
}

pub(crate) enum StorageError<E> {
    Read(E),
    ColumnLength { slot: usize, max: i64 },
    RowSize { data_bytes: i64, key_bytes: i64 },
}

pub(crate) fn validate_storage<E>(
    columns: impl IntoIterator<Item = Result<StorageColumn, E>>,
    inrow_threshold: i64,
    limits: StorageLimits,
) -> Result<(), StorageError<E>> {
    let lob_budget = inrow_threshold.max(limits.lob_handle_bytes);
    let mut data_bytes = 0;
    let mut key_bytes = 0;
    let mut has_lob_key = false;
    for (slot, column) in columns.into_iter().enumerate() {
        let column = column.map_err(StorageError::Read)?;
        let mut bytes = column
            .width
            .checked_bytes(limits.varchar_bytes)
            .map_err(|max| StorageError::ColumnLength { slot, max })?;
        if column.width.lob_max.is_some() {
            if bytes <= 0 {
                bytes = column.collection_default.unwrap_or(bytes);
            }
            bytes = bytes.min(lob_budget);
        }
        match column.key {
            StorageKey::Data => data_bytes += bytes,
            StorageKey::RowKey => key_bytes += bytes,
            StorageKey::LobRowKey => has_lob_key = true,
        }
    }
    if has_lob_key {
        key_bytes = limits.key_bytes;
    }
    if data_bytes + key_bytes > limits.row_bytes {
        Err(StorageError::RowSize {
            data_bytes,
            key_bytes,
        })
    } else {
        Ok(())
    }
}

pub(crate) enum ColumnKey {
    None,
    Primary,
    HeapPrimary,
}

pub(crate) enum TimestampPosition {
    None,
    First,
    Later,
}

pub(crate) enum Error<E> {
    Service(E),
    ColumnLength { slot: usize, max: i64 },
    RowSize,
    DuplicatePrimary,
    MultipleInlinePrimary,
    PrimaryNullable,
    KeyLength,
    InvalidKeyColumn(usize),
    TooManyKeys,
    DuplicateAutoIncrement,
    InvisibleColumns,
    NoUserColumns,
    InvalidElement,
}

pub(crate) trait Writer {
    type Error;

    fn prepare_column(&mut self, slot: usize) -> Result<Column, Self::Error>;
    fn preserve_generated_default(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn column_key_bytes(&self, slot: usize) -> Result<i64, Self::Error>;
    fn apply_column_key(&mut self, slot: usize, key: ColumnKey) -> Result<(), Self::Error>;
    fn publish_column(
        &mut self,
        slot: usize,
        timestamp: TimestampPosition,
    ) -> Result<(), Self::Error>;
    fn publish_hidden_columns(&mut self) -> Result<(), Self::Error>;
    fn has_user_column(&self) -> Result<bool, Self::Error>;
    fn apply_table_primary(&mut self, slot: usize, heap: bool) -> Result<(), Self::Error>;
    fn finish_columns(&mut self, auto_increment: Option<u64>);
}

fn column_row_bytes<E>(
    slot: usize,
    width: &ColumnWidth,
    limits: &StorageLimits,
) -> Result<i64, Error<E>> {
    let bytes = width
        .checked_bytes(limits.varchar_bytes)
        .map_err(|max| Error::ColumnLength { slot, max })?;
    if width.lob_max.is_some() {
        return Ok(bytes.min(limits.lob_handle_bytes));
    }
    Ok(bytes)
}

fn record_index<E>(indexes: &mut Vec<usize>, ordinal: usize, limit: usize) -> Result<(), Error<E>> {
    if indexes.len() == limit {
        return Err(Error::TooManyKeys);
    }
    indexes.push(ordinal);
    Ok(())
}

pub(crate) fn apply<W: Writer>(
    steps: impl IntoIterator<Item = (usize, TableElementEffect)>,
    pass: Pass,
    limits: Limits,
    indexes: &mut Vec<usize>,
    writer: &mut W,
) -> Result<(), Error<W::Error>> {
    use Error::*;
    let mut row_bytes = 0;
    let mut has_primary = pass.has_primary_key;
    let mut heap_inline_primary = false;
    let mut table_primary = None;
    let mut auto_increment = None;
    let mut has_timestamp = false;
    let mut has_visible = false;
    let mut foreign_keys = 0;

    for (ordinal, effect) in steps {
        match effect {
            TableElementEffect::Column(slot) => {
                let column = writer.prepare_column(slot).map_err(Service)?;
                row_bytes += column_row_bytes(slot, &column.width, &limits.storage)?;
                if row_bytes > limits.storage.row_bytes {
                    return Err(RowSize);
                }
                writer.preserve_generated_default(slot).map_err(Service)?;
                let key = if !column.inline_primary {
                    ColumnKey::None
                } else if pass.heap {
                    heap_inline_primary = true;
                    record_index(indexes, ordinal, limits.indexes)?;
                    ColumnKey::HeapPrimary
                } else {
                    if has_primary {
                        return Err(MultipleInlinePrimary);
                    }
                    if column.explicit_null {
                        return Err(PrimaryNullable);
                    }
                    if column.string_key {
                        let bytes = writer.column_key_bytes(slot).map_err(Service)?;
                        if bytes > limits.storage.key_bytes {
                            return Err(KeyLength);
                        }
                        if bytes <= 0 {
                            return Err(InvalidKeyColumn(slot));
                        }
                    }
                    has_primary = true;
                    ColumnKey::Primary
                };
                writer.apply_column_key(slot, key).map_err(Service)?;

                if column.unique {
                    record_index(indexes, ordinal, limits.indexes)?;
                }
                if column.auto_increment && auto_increment.replace(column.id).is_some() {
                    return Err(DuplicateAutoIncrement);
                }

                let timestamp = if !column.timestamp {
                    TimestampPosition::None
                } else if std::mem::replace(&mut has_timestamp, true) {
                    TimestampPosition::Later
                } else {
                    TimestampPosition::First
                };
                writer.publish_column(slot, timestamp).map_err(Service)?;
                has_visible |= column.visible;
            }
            TableElementEffect::PrimaryKey(slot) => {
                if heap_inline_primary || (!pass.heap && table_primary.is_some()) {
                    return Err(DuplicatePrimary);
                }
                table_primary = Some(slot);
                if pass.heap {
                    record_index(indexes, ordinal, limits.indexes)?;
                }
            }
            TableElementEffect::Index => record_index(indexes, ordinal, limits.indexes)?,
            TableElementEffect::ForeignKey => {
                foreign_keys += 1;
                if foreign_keys > limits.indexes {
                    return Err(TooManyKeys);
                }
            }
            TableElementEffect::Invalid => return Err(InvalidElement),
        }
    }

    writer.publish_hidden_columns().map_err(Service)?;
    if !pass.query_columns && !has_visible {
        return Err(InvisibleColumns);
    }
    if !writer.has_user_column().map_err(Service)? {
        return Err(NoUserColumns);
    }
    if let Some(slot) = table_primary.filter(|_| !pass.heap) {
        if has_primary {
            return Err(DuplicatePrimary);
        }
        writer.apply_table_primary(slot, false).map_err(Service)?;
    }
    writer.finish_columns(auto_increment);
    if let Some(slot) = table_primary.filter(|_| pass.heap) {
        if heap_inline_primary {
            return Err(DuplicatePrimary);
        }
        writer.apply_table_primary(slot, true).map_err(Service)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Table {
        column_error: Option<i32>,
        finished: bool,
    }

    impl Writer for Table {
        type Error = i32;

        fn prepare_column(&mut self, _slot: usize) -> Result<Column, i32> {
            if let Some(error) = self.column_error {
                return Err(error);
            }
            Ok(Column {
                id: 1,
                width: ColumnWidth {
                    bytes: 0,
                    varchar: false,
                    lob_max: None,
                },
                string_key: false,
                inline_primary: false,
                explicit_null: false,
                unique: true,
                auto_increment: false,
                timestamp: false,
                visible: true,
            })
        }

        fn preserve_generated_default(&mut self, _slot: usize) -> Result<(), i32> {
            Ok(())
        }

        fn column_key_bytes(&self, _slot: usize) -> Result<i64, i32> {
            unreachable!("no string key")
        }

        fn apply_column_key(&mut self, _slot: usize, _key: ColumnKey) -> Result<(), i32> {
            Ok(())
        }

        fn publish_column(
            &mut self,
            _slot: usize,
            _timestamp: TimestampPosition,
        ) -> Result<(), i32> {
            Ok(())
        }

        fn publish_hidden_columns(&mut self) -> Result<(), i32> {
            Ok(())
        }

        fn has_user_column(&self) -> Result<bool, i32> {
            Ok(true)
        }

        fn apply_table_primary(&mut self, _slot: usize, _heap: bool) -> Result<(), i32> {
            unreachable!("no table primary key")
        }

        fn finish_columns(&mut self, _auto_increment: Option<u64>) {
            self.finished = true;
        }
    }

    fn apply_with_one_index(
        steps: impl IntoIterator<Item = (usize, TableElementEffect)>,
        query_columns: bool,
        indexes: &mut Vec<usize>,
        table: &mut Table,
    ) -> Result<(), Error<i32>> {
        apply(
            steps,
            Pass {
                heap: false,
                query_columns,
                has_primary_key: false,
            },
            Limits {
                indexes: 1,
                storage: storage_limits(),
            },
            indexes,
            table,
        )
    }

    fn storage_limits() -> StorageLimits {
        StorageLimits {
            row_bytes: 100,
            varchar_bytes: 100,
            lob_handle_bytes: 30,
            key_bytes: 50,
        }
    }

    #[test]
    fn final_storage_reports_column_length_before_aggregate_size() {
        let columns = [60, 60, 101, 0].into_iter().map(|bytes| {
            assert_ne!(bytes, 0, "columns after a width error should not be read");
            Ok::<_, ()>(StorageColumn {
                width: ColumnWidth {
                    bytes,
                    varchar: true,
                    lob_max: None,
                },
                collection_default: None,
                key: StorageKey::Data,
            })
        });
        assert!(matches!(
            validate_storage(columns, 0, storage_limits()),
            Err(StorageError::ColumnLength { slot: 2, max: 100 })
        ));
    }

    #[test]
    fn final_storage_caps_collection_bytes_and_replaces_the_lob_rowkey_size() {
        let columns = [
            StorageColumn {
                width: ColumnWidth {
                    bytes: 0,
                    varchar: false,
                    lob_max: Some(999),
                },
                collection_default: Some(90),
                key: StorageKey::Data,
            },
            StorageColumn {
                width: ColumnWidth {
                    bytes: 99,
                    varchar: true,
                    lob_max: None,
                },
                collection_default: None,
                key: StorageKey::RowKey,
            },
            StorageColumn {
                width: ColumnWidth {
                    bytes: 99,
                    varchar: false,
                    lob_max: Some(999),
                },
                collection_default: None,
                key: StorageKey::LobRowKey,
            },
        ];
        assert!(matches!(
            validate_storage(columns.into_iter().map(Ok::<_, ()>), 51, storage_limits()),
            Err(StorageError::RowSize {
                data_bytes: 51,
                key_bytes: 50
            })
        ));
    }

    #[test]
    fn ctas_counts_declared_unique_key_in_projection_pass() {
        let mut indexes = Vec::new();
        let mut declaration = Table::default();
        assert!(apply_with_one_index(
            [(0, TableElementEffect::Column(0))],
            false,
            &mut indexes,
            &mut declaration
        )
        .is_ok());
        assert!(declaration.finished);

        let mut projection = Table::default();
        let result = apply_with_one_index(
            [(1, TableElementEffect::Index)],
            true,
            &mut indexes,
            &mut projection,
        );
        assert!(matches!(result, Err(Error::TooManyKeys)));
        assert_eq!(indexes, [0]);
        assert!(!projection.finished);
    }

    #[test]
    fn column_failure_precedes_later_index_limit() {
        let mut indexes = vec![0];
        let mut table = Table {
            column_error: Some(42),
            ..Table::default()
        };
        let result = apply_with_one_index(
            [
                (1, TableElementEffect::Column(0)),
                (2, TableElementEffect::Index),
            ],
            false,
            &mut indexes,
            &mut table,
        );
        assert!(matches!(result, Err(Error::Service(42))));
        assert_eq!(indexes, [0]);
        assert!(!table.finished);
    }
}
