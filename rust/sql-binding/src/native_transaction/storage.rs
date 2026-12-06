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

use sql_scalar::{ColumnDesc, Error, Row, RowLayout, ValueRef};
use sql_types::{
    BinaryStringType, CharacterType, CollationCoercibility, IntegerType, SqlType, TextCollation,
    TextType,
};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeRowLayout, NativeScanRow, NativeStorageColumn,
};

/// A borrowed row in the cursor's projection order. The visitor must return
/// before the cursor advances, so neither the row nor its slices can escape.
pub struct RowRef<'row> {
    raw: &'row NativeScanRow,
    physical: &'row NativeRowLayout,
    layout: &'row RowLayout,
}

impl<'row> RowRef<'row> {
    pub(super) fn new(
        raw: &'row NativeScanRow,
        physical: &'row NativeRowLayout,
        layout: &'row RowLayout,
    ) -> Self {
        debug_assert_eq!(physical.columns.len(), layout.len());
        Self {
            raw,
            physical,
            layout,
        }
    }
}

impl Row for RowRef<'_> {
    fn layout(&self) -> &RowLayout {
        self.layout
    }

    fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error> {
        let column = self.physical.columns.get(slot).ok_or(Error::MissingInput)?;
        super::decode_value(
            self.raw.cell(slot),
            column.data_type,
            column.nullable_for_read,
        )
        .map_err(|_| Error::InvalidRow)
    }
}

pub(crate) fn logical_layout(columns: &[NativeStorageColumn]) -> Option<RowLayout> {
    let columns = columns
        .iter()
        .map(|column| {
            Some(ColumnDesc {
                ty: logical_type(
                    column.data_type,
                    column.size,
                    CollationCoercibility::Implicit,
                )?,
                nullable: column.nullable_for_read,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(RowLayout::new(columns))
}

pub(crate) fn logical_type(
    kind: NativeColumnType,
    size: u32,
    coercibility: CollationCoercibility,
) -> Option<SqlType> {
    Some(match kind {
        NativeColumnType::Varbinary => SqlType::Varbinary(BinaryStringType {
            max_bytes: size,
            coercibility,
        }),
        NativeColumnType::Utf8mb4GeneralCi => SqlType::Varchar(CharacterType {
            max_chars: size,
            text: TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, coercibility),
        }),
        kind => SqlType::Integer(IntegerType::Signed(kind.signed_width()?)),
    })
}
