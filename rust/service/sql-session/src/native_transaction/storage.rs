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

use row_data::{ColumnDesc, Error, Row, RowLayout, ValueRef};
use sql_types::{
    BinaryStringType, CharacterType, CollationCoercibility, FractionalSecondsPrecision, IntegerType, SqlType, TemporalType, TextCollation,
    TextType,
};

use crate::native_bridge::ffi::{
    scan_native_rows, NativeBoundCell, NativeBoundCellKind, NativeColumnType, NativeRowLayout,
    NativeScanKind, NativeScanRequest, NativeScanRow, NativeStorageColumn,
};
use cxx::UniquePtr;
use table_scan::{IndexKey, KeyPart, Scan, ScanRequest};
use table_access::point_adapter;
use transactions::SavepointStatement;

pub(super) fn open_scan(
    statement: &mut SavepointStatement<'_>,
    request: &ScanRequest<'_>,
    layout: &NativeRowLayout,
    code: &mut i32,
) -> UniquePtr<NativeScanRow> {
    let primary;
    let index;
    let (kind, integer, start, end) = match &request.scan {
        Scan::All => (NativeScanKind::Full, 0, &[][..], &[][..]),
        Scan::Point(key) => (NativeScanKind::IntegerPoint, *key, &[][..], &[][..]),
        Scan::PrimaryRange { first, last } => {
            primary = (
                bound_cell(KeyPart::Value(IndexKey::Signed(*first))),
                bound_cell(KeyPart::Value(IndexKey::Signed(*last))),
            );
            (NativeScanKind::Range, 0, std::slice::from_ref(&primary.0), std::slice::from_ref(&primary.1))
        }
        Scan::Index(range) => {
            index = (range.start().map(bound_cell), range.end().map(bound_cell));
            (NativeScanKind::Range, 0, &index.0[..], &index.1[..])
        }
    };
    let request = NativeScanRequest {
        table_id: request.table_id,
        tablet_id: request.tablet_id,
        catalog_version: request.catalog_version,
        table_version: request.table_version,
        kind,
        integer,
        start,
        end,
    };
    scan_native_rows(point_adapter::statement(statement), &request, layout, code)
}

fn bound_cell(part: KeyPart<'_>) -> NativeBoundCell<'_> {
    let (kind, integer, bytes) = match part {
        KeyPart::Minimum => (NativeBoundCellKind::Minimum, 0, &[][..]),
        KeyPart::Maximum => (NativeBoundCellKind::Maximum, 0, &[][..]),
        KeyPart::Value(IndexKey::Signed(value)) => (NativeBoundCellKind::Signed, value, &[][..]),
        KeyPart::Value(IndexKey::Bytes(bytes)) => (NativeBoundCellKind::Bytes, 0, bytes),
    };
    NativeBoundCell {
        kind,
        integer,
        bytes,
    }
}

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
        let cell = self.raw.cell(slot);
        let decoded = if column.data_type == NativeColumnType::MysqlDateTime {
            super::decode_mysql_datetime(cell, column.nullable_for_read)
        } else {
            super::decode_value(cell, column.data_type, column.nullable_for_read)
        };
        decoded.map_err(|_| Error::InvalidRow)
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
                    column.scale,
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
    scale: i16,
    coercibility: CollationCoercibility,
) -> Option<SqlType> {
    Some(match kind {
        NativeColumnType::Timestamp => SqlType::Temporal(TemporalType::Timestamp(
            FractionalSecondsPrecision::new(u64::try_from(scale).ok()?)?,
        )),
        NativeColumnType::MysqlDateTime => SqlType::Temporal(TemporalType::DateTime(
            FractionalSecondsPrecision::new(u64::try_from(scale).ok()?)?,
        )),
        NativeColumnType::Varbinary => SqlType::Varbinary(BinaryStringType {
            max_bytes: size,
            coercibility,
        }),
        kind if kind.is_utf8mb4() => {
            let ty = CharacterType {
                max_chars: size,
                text: TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, coercibility),
            };
            if kind == NativeColumnType::Utf8mb4CharGeneralCi {
                SqlType::Char(ty)
            } else {
                SqlType::Varchar(ty)
            }
        }
        kind => SqlType::Integer(IntegerType::Signed(kind.signed_width()?)),
    })
}
