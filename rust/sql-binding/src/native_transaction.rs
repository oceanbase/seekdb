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

//! Native execution handles for one local transaction.

use std::time::Duration;

use cxx::UniquePtr;
use table_access::{point_adapter, SavepointStatement, WriteTransaction};

use crate::native_bridge::ffi::{
    NativePointCell, NativePointCellKind, NativePointLayout, NativeScanRow, get_native_point,
    insert_native_point, update_native_point,
};
use crate::native_catalog::{Access, CatalogError, Session, Table, point_layout, row_columns};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionError {
    Catalog(CatalogError),
    InvalidTimeout,
    StatementFailed,
    Engine(i32),
    InvalidHandle,
}

pub struct Transaction<'session> {
    session: &'session mut Session,
    active: ActiveTransaction,
}

// Connection-owned transaction state. A statement borrows this handle and the
// session separately, so the connection never stores a borrow of itself.
pub(crate) struct ActiveTransaction {
    inner: WriteTransaction,
}

pub struct Statement<'txn, 'session> {
    inner: SavepointStatement<'txn>,
    session: &'session Session,
    failed: bool,
}

/// A point lookup result holds the engine scan and borrows its statement.
/// Copy borrowed bytes before issuing another lookup or finishing the statement.
///
/// ```compile_fail,E0499
/// use sql_binding::{native_catalog::Table, native_transaction::Statement};
///
/// fn advance(statement: &mut Statement<'_, '_>, table: &Table) {
///     let row = statement.get(table, 1).unwrap().unwrap();
///     let payload = row.payload().unwrap();
///     let _next = statement.get(table, 2).unwrap();
///     assert_eq!(payload, b"first");
/// }
/// ```
///
/// ```compile_fail,E0505
/// use sql_binding::{native_catalog::Table, native_transaction::Statement};
///
/// fn close(mut statement: Statement<'_, '_>, table: &Table) {
///     let row = statement.get(table, 1).unwrap().unwrap();
///     let payload = row.payload().unwrap();
///     statement.finish().unwrap();
///     assert_eq!(payload, b"first");
/// }
/// ```
pub struct Row<'statement> {
    inner: UniquePtr<NativeScanRow>,
    key: i64,
    has_payload: bool,
    // The scan holds an MVCC read context owned by its transaction.
    _statement: std::marker::PhantomData<&'statement mut ()>,
}

const KEY_COLUMN: usize = 0;
const PAYLOAD_COLUMN: usize = 1;
const INVALID_PHYSICAL_ROW: ExecutionError = ExecutionError::Engine(-4016);

impl Session {
    pub fn begin(&mut self, timeout: Duration) -> Result<Transaction<'_>, ExecutionError> {
        let active = ActiveTransaction::begin(self, timeout)?;
        Ok(Transaction { session: self, active })
    }
}

impl<'session> Transaction<'session> {
    pub fn statement(&mut self) -> Result<Statement<'_, '_>, ExecutionError> {
        self.active.statement(self.session)
    }

    pub fn commit(self) -> Result<(), ExecutionError> {
        self.active.commit()
    }

    pub fn rollback(self) -> Result<(), ExecutionError> {
        self.active.rollback()
    }
}

impl ActiveTransaction {
    pub(crate) fn begin(session: &Session, timeout: Duration) -> Result<Self, ExecutionError> {
        let timeout_us = i64::try_from(timeout.as_micros()).map_err(|_| ExecutionError::InvalidTimeout)?;
        if timeout_us == 0 {
            return Err(ExecutionError::InvalidTimeout);
        }
        let inner = WriteTransaction::begin_for_connection(session.connection_id(), timeout_us)
            .map_err(transaction_error)?;
        Ok(Self { inner })
    }

    pub(crate) fn statement<'txn, 'session>(
        &'txn mut self, session: &'session Session,
    ) -> Result<Statement<'txn, 'session>, ExecutionError> {
        let inner = self.inner.savepoint_statement().map_err(transaction_error)?;
        Ok(Statement { inner, session, failed: false })
    }

    pub(crate) fn commit(self) -> Result<(), ExecutionError> {
        self.inner.commit().map_err(transaction_error)
    }

    pub(crate) fn rollback(self) -> Result<(), ExecutionError> {
        self.inner.rollback().map_err(transaction_error)
    }
}

impl Statement<'_, '_> {
    pub fn insert(&mut self, table: &Table, key: i64, payload: Option<&[u8]>) -> Result<(), ExecutionError> {
        self.validate(table, Access::Insert)?;
        let layout = self.load_layout(table)?;
        self.write_insert(table, &layout, key, payload)
    }

    pub(crate) fn insert_bound(
        &mut self, table: &Table, layout: &NativePointLayout, key: i64, payload: Option<&[u8]>,
    ) -> Result<(), ExecutionError> {
        self.validate(table, Access::Insert)?;
        self.write_insert(table, layout, key, payload)
    }

    fn write_insert(
        &mut self, table: &Table, layout: &NativePointLayout, key: i64, payload: Option<&[u8]>,
    ) -> Result<(), ExecutionError> {
        let tablet_id = self.require_row_storage(table, layout)?;
        let code = insert_native_point(
            point_adapter::statement(&mut self.inner),
            table.id(), table.catalog_version(), table.version(), tablet_id, layout, key,
            payload.is_some(), payload.unwrap_or_default(),
        );
        self.failed |= code != 0;
        check_code(code)
    }

    pub fn update(
        &mut self, table: &Table, key: Option<i64>, payload: Option<&[u8]>,
    ) -> Result<(u64, bool), ExecutionError> {
        self.validate(table, Access::Update)?;
        let Some(key) = key else {
            return Ok((0, false));
        };
        let layout = self.load_layout(table)?;
        self.write_update(table, &layout, key, payload)
    }

    pub(crate) fn update_bound(
        &mut self, table: &Table, layout: &NativePointLayout, key: Option<i64>, payload: Option<&[u8]>,
    ) -> Result<(u64, bool), ExecutionError> {
        self.validate(table, Access::Update)?;
        let Some(key) = key else {
            return Ok((0, false));
        };
        self.write_update(table, layout, key, payload)
    }

    fn write_update(
        &mut self, table: &Table, layout: &NativePointLayout, key: i64, payload: Option<&[u8]>,
    ) -> Result<(u64, bool), ExecutionError> {
        let tablet_id = self.require_row_storage(table, layout)?;
        let before = self.lookup(table, layout, tablet_id, key)?;
        let Some(row) = before.as_ref() else {
            return Ok((0, false));
        };
        let (_, previous) = self.decode(row, key)?;
        // Compare the stored NULL state and bytes for the affected-row count.
        let changed = previous != payload;
        // A same-value UPDATE still acquires the storage write lock.
        let code = update_native_point(
            point_adapter::statement(&mut self.inner),
            table.id(), table.catalog_version(), table.version(), tablet_id, layout, key,
            payload.is_some(), payload.unwrap_or_default(), before,
        );
        self.failed |= code != 0;
        check_code(code)?;
        Ok((1, changed))
    }

    /// Return `Ok(None)` when the key is absent and `Err` for an invalid physical row.
    pub fn get(&mut self, table: &Table, key: i64) -> Result<Option<Row<'_>>, ExecutionError> {
        self.validate(table, Access::Select)?;
        let layout = self.load_layout(table)?;
        self.scan(table, &layout, key)
    }

    fn load_layout(&mut self, table: &Table) -> Result<NativePointLayout, ExecutionError> {
        let layout = self.session.catalog().and_then(|mut catalog| {
            let columns = catalog.columns(table)?;
            let (key, payload) = row_columns(&columns).ok_or(CatalogError::UnsupportedTable)?;
            Ok(point_layout(key, payload))
        });
        self.failed |= layout.is_err();
        layout.map_err(ExecutionError::Catalog)
    }

    pub(crate) fn get_bound(
        &mut self, table: &Table, layout: &NativePointLayout, key: i64,
    ) -> Result<Option<Row<'_>>, ExecutionError> {
        self.validate(table, Access::Select)?;
        self.scan(table, layout, key)
    }

    fn scan(
        &mut self, table: &Table, layout: &NativePointLayout, key: i64,
    ) -> Result<Option<Row<'_>>, ExecutionError> {
        let tablet_id = self.require_row_storage(table, layout)?;
        let inner = self.lookup(table, layout, tablet_id, key)?;
        let Some(raw) = inner.as_ref() else {
            return Ok(None);
        };
        let (key, payload) = self.decode(raw, key)?;
        let has_payload = payload.is_some();
        Ok(Some(Row {
            inner, key, has_payload, _statement: std::marker::PhantomData,
        }))
    }

    fn lookup(
        &mut self, table: &Table, layout: &NativePointLayout, tablet_id: u64, key: i64,
    ) -> Result<UniquePtr<NativeScanRow>, ExecutionError> {
        let mut code = 0;
        let inner = get_native_point(
            point_adapter::statement(&mut self.inner),
            table.id(), table.catalog_version(), table.version(), tablet_id, layout, key, &mut code,
        );
        self.failed |= code != 0;
        check_code(code)?;
        Ok(inner)
    }

    fn decode<'row>(
        &mut self, row: &'row NativeScanRow, expected_key: i64,
    ) -> Result<(i64, Option<&'row [u8]>), ExecutionError> {
        let result = decode_point(row.cell(KEY_COLUMN), row.cell(PAYLOAD_COLUMN), expected_key);
        self.failed |= result.is_err();
        result
    }

    pub fn finish(self) -> Result<(), ExecutionError> {
        self.inner.finish(!self.failed).map_err(transaction_error)
    }

    fn require_row_storage(
        &mut self, table: &Table, layout: &NativePointLayout,
    ) -> Result<u64, ExecutionError> {
        let result = self.session.catalog().and_then(|mut catalog| catalog.require_row_storage(table))
            .and_then(|tablet_id| {
                if layout.key.autoincrement { Err(CatalogError::UnsupportedTable) } else { Ok(tablet_id) }
            });
        self.failed |= result.is_err();
        result.map_err(ExecutionError::Catalog)
    }

    fn validate(&mut self, table: &Table, access: Access) -> Result<(), ExecutionError> {
        if self.failed {
            return Err(ExecutionError::StatementFailed);
        }
        let result = self.session.catalog().and_then(|mut catalog| catalog.validate(table, access));
        self.failed |= result.is_err();
        result.map_err(ExecutionError::Catalog)
    }
}

impl Row<'_> {
    pub fn key(&self) -> i64 {
        self.key
    }

    /// Return `None` for a SQL NULL and `Some(&[])` for an empty binary value.
    pub fn payload(&self) -> Option<&[u8]> {
        self.has_payload.then(|| self.inner.cell(PAYLOAD_COLUMN).bytes)
    }
}

fn decode_point<'row>(
    key: NativePointCell<'_>, payload: NativePointCell<'row>, expected_key: i64,
) -> Result<(i64, Option<&'row [u8]>), ExecutionError> {
    if key.kind != NativePointCellKind::Bytes {
        return Err(INVALID_PHYSICAL_ROW);
    }
    let bytes = key.bytes.try_into().map_err(|_| INVALID_PHYSICAL_ROW)?;
    // ObStorageDatum's materialized signed integer is an in-memory i64.
    let key = i64::from_ne_bytes(bytes);
    if key != expected_key {
        return Err(INVALID_PHYSICAL_ROW);
    }
    let payload = match payload.kind {
        NativePointCellKind::Null => None,
        NativePointCellKind::Bytes => Some(payload.bytes),
        _ => return Err(INVALID_PHYSICAL_ROW),
    };
    Ok((key, payload))
}

fn check_code(code: i32) -> Result<(), ExecutionError> {
    if code == 0 { Ok(()) } else { Err(ExecutionError::Engine(code)) }
}

fn transaction_error(error: table_access::Error) -> ExecutionError {
    if error == table_access::Error::Unexpected {
        ExecutionError::InvalidHandle
    } else {
        ExecutionError::Engine(error.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_negative_key_and_preserves_null_and_empty_payload() {
        let integer = (-128_007_i64).to_ne_bytes();
        let key = || NativePointCell { kind: NativePointCellKind::Bytes, bytes: &integer };
        let null = NativePointCell { kind: NativePointCellKind::Null, bytes: &[] };
        let empty = NativePointCell { kind: NativePointCellKind::Bytes, bytes: &[] };
        assert_eq!(decode_point(key(), null, -128_007), Ok((-128_007, None)));
        assert_eq!(decode_point(key(), empty, -128_007), Ok((-128_007, Some(&[][..]))));
    }

    #[test]
    fn rejects_invalid_physical_cells_and_an_unexpected_primary_key() {
        let integer = 11_i64.to_ne_bytes();
        let bytes = |bytes| NativePointCell { kind: NativePointCellKind::Bytes, bytes };
        assert_eq!(
            decode_point(bytes(&integer[..4]), bytes(b"previous"), 11),
            Err(INVALID_PHYSICAL_ROW),
        );
        assert_eq!(
            decode_point(bytes(&integer), bytes(b"previous"), 12),
            Err(INVALID_PHYSICAL_ROW),
        );
        let invalid = NativePointCell { kind: NativePointCellKind::Invalid, bytes: &[] };
        assert_eq!(decode_point(bytes(&integer), invalid, 11), Err(INVALID_PHYSICAL_ROW));
    }
}
