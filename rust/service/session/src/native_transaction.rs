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

use std::{ops::ControlFlow, time::Duration};

use cxx::UniquePtr;
use row_data::{Row as ScalarRow, RowLayout, Value, ValueRef};
use sql_types::{CollationCoercibility, TextCollation, TextType};
use table_scan::{Cell, IndexKey, IndexRange, Scan, ScanRequest};
use table_access::point_adapter;
use transactions::{SavepointStatement, WriteTransaction};

use crate::native_bridge::ffi::{
    NativeColumnType, NativeCreateTable, NativeMutation, NativePointCell, NativePointCellKind, NativeRowLayout, NativeRowWrite,
    NativeScanRow, NativeWriteCell, NativeWriteCellKind, get_native_point,
    insert_native_point, update_native_point, write_native_row,
};
use crate::native_catalog::{Access, CatalogError, NativeIndexFact, Session, Table, point_layout, row_columns, storage_column};

pub mod storage;
mod reader;
pub(crate) mod writer;
use storage::RowRef;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionError {
    Catalog(CatalogError),
    InvalidTimeout,
    ResultTooLarge,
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
/// use sql_session::{native_catalog::Table, native_transaction::Statement};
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
/// use sql_session::{native_catalog::Table, native_transaction::Statement};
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

pub use physical_plan::RowSelection;

pub(crate) struct StorageTable {
    id: u64,
    tablet_id: u64,
    catalog_version: i64,
    table_version: i64,
    layout: NativeRowLayout,
    row_layout: RowLayout,
    indexes: Vec<(IndexStorage, usize)>,
}

pub(crate) struct IndexStorage {
    pub(crate) fact: NativeIndexFact,
    layout: NativeRowLayout,
    row_layout: RowLayout,
    pub(crate) key_column: u64,
}

impl StorageTable {
    pub(crate) fn row_layout(&self) -> &RowLayout {
        &self.row_layout
    }

    pub(crate) fn column_id(&self, slot: usize) -> u64 {
        self.layout.columns[slot].id
    }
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

pub(crate) struct ReadStatement<'a, 'txn, 'session> {
    statement: std::cell::RefCell<&'a mut Statement<'txn, 'session>>,
    prepared_layout: Option<&'a NativeRowLayout>,
    closed: Option<&'a std::sync::atomic::AtomicBool>,
}

pub(crate) struct ReadCursor<'a> {
    closed: Option<&'a std::sync::atomic::AtomicBool>,
    raw: UniquePtr<NativeScanRow>,
    layout: &'a NativeRowLayout,
    row_layout: &'a RowLayout,
    point: Option<i64>,
    done: bool,
}

impl ReadCursor<'_> {
    pub(crate) fn advance(&mut self) -> Result<Option<RowRef<'_>>, ExecutionError> {
        if crate::native_connection::disconnected(self.closed) {
            return Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED));
        }
        if self.done { return Ok(None); }
        let mut found = false;
        check_code(self.raw.pin_mut().advance(&mut found))?;
        self.done = !found || self.point.is_some();
        if !found { return Ok(None); }
        let row = RowRef::new(self.raw.as_ref().ok_or(ExecutionError::InvalidHandle)?, self.layout, self.row_layout);
        if let Some(key) = self.point {
            if row.value(0).map_err(|_| INVALID_PHYSICAL_ROW)? != ValueRef::Signed(key) {
                return Err(INVALID_PHYSICAL_ROW);
            }
        }
        Ok(Some(row))
    }
}

impl<'a, 'txn, 'session> ReadStatement<'a, 'txn, 'session> {
    pub(crate) fn new(statement: &'a mut Statement<'txn, 'session>, closed: Option<&'a std::sync::atomic::AtomicBool>) -> Self {
        Self { statement: std::cell::RefCell::new(statement), closed, prepared_layout: None }
    }

    pub(crate) fn for_prepared_point(
        statement: &'a mut Statement<'txn, 'session>,
        closed: Option<&'a std::sync::atomic::AtomicBool>,
        layout: &'a NativeRowLayout,
    ) -> Self {
        Self { prepared_layout: Some(layout), ..Self::new(statement, closed) }
    }

    fn open<'s>(&'s self, request: &ScanRequest<'_>, layout: &'s NativeRowLayout, row_layout: &'s RowLayout)
        -> Result<ReadCursor<'s>, ExecutionError>
    {
        let mut code = 0;
        let raw = storage::open_scan(&mut self.statement.borrow_mut().inner, request, layout, &mut code);
        check_code(code)?;
        if raw.is_null() { return Err(ExecutionError::InvalidHandle); }
        let point = match request.scan { Scan::Point(key) => Some(key), _ => None };
        Ok(ReadCursor { closed: self.closed, raw, layout, row_layout, point, done: false })
    }

    pub(crate) fn scan<'s>(&'s self, storage: &'s StorageTable, selection: RowSelection) -> Result<ReadCursor<'s>, ExecutionError> {
        let scan = match selection {
            RowSelection::Full => Scan::All,
            RowSelection::PrimaryKey(key_value) if signed_value_fits(storage.layout.columns[0].data_type, key_value) =>
                Scan::Point(key_value),
            RowSelection::PrimaryKey(_) => return Ok(ReadCursor { closed: self.closed, raw: UniquePtr::null(), layout: &storage.layout, row_layout: &storage.row_layout, point: None, done: true }),
        };
        let request = ScanRequest {
            table_id: storage.id, tablet_id: storage.tablet_id, catalog_version: storage.catalog_version,
            table_version: storage.table_version, scan,
        };
        self.open(&request, &storage.layout, &storage.row_layout)
    }

    pub(crate) fn index<'s>(&'s self, storage: &StorageTable, index: &'s IndexStorage, value: &Value) -> Result<ReadCursor<'s>, ExecutionError> {
        let key = match value {
            Value::Signed(integer) => {
                if !signed_value_fits(index.layout.columns[0].data_type, *integer) {
                    return Ok(ReadCursor { closed: self.closed, raw: UniquePtr::null(), layout: &index.layout, row_layout: &index.row_layout, point: None, done: true });
                }
                IndexKey::Signed(*integer)
            }
            Value::Text(bytes, _) | Value::Binary(bytes)
                if matches!(index.layout.columns[0].data_type,
                    NativeColumnType::Varbinary | NativeColumnType::Utf8mb4GeneralCi) => IndexKey::Bytes(bytes),
            _ => return Err(ExecutionError::InvalidHandle),
        };
        let request = ScanRequest {
            table_id: index.fact.id, tablet_id: index.fact.tablet_id, catalog_version: storage.catalog_version,
            table_version: index.fact.version, scan: Scan::Index(IndexRange::prefix(key)),
        };
        self.open(&request, &index.layout, &index.row_layout)
    }
}

impl Statement<'_, '_> {
    pub fn insert(&mut self, table: &Table, key: i64, payload: Option<&[u8]>) -> Result<(), ExecutionError> {
        self.validate(table, Access::Insert)?;
        let layout = self.load_layout(table)?;
        self.write_insert(table, &layout, key, payload)
    }

    fn write_insert(
        &mut self, table: &Table, layout: &NativeRowLayout, key: i64, payload: Option<&[u8]>,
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

    fn write_update(
        &mut self, table: &Table, layout: &NativeRowLayout, key: i64, payload: Option<&[u8]>,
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

    /// Visit ordinary table rows using the same statement snapshot as point writes.
    pub fn visit(
        &mut self, table: &Table, selection: RowSelection,
        consume: impl FnMut(RowRef<'_>) -> Result<ControlFlow<()>, ExecutionError>,
    ) -> Result<(), ExecutionError> {
        let storage = self.prepare_storage(table, Access::Select)?;
        let result = self.visit_storage(&storage, selection, consume);
        self.failed |= result.is_err();
        result
    }

    pub(crate) fn index_storage(
        catalog: &crate::native_catalog::Catalog<'_>, fact: NativeIndexFact, base_key: u64,
    ) -> Result<Option<IndexStorage>, CatalogError> {
        if !fact.ordinary_local || !fact.available || fact.partitioned || fact.tablet_id == 0 {
            return Ok(None);
        }
        let mut columns = catalog.columns_at(fact.id, fact.version)?;
        columns.sort_by_key(|column| (column.key_position, column.id));
        let [key, primary] = columns.as_slice() else { return Ok(None); };
        if key.key_position != 1 || primary.key_position != 2 || primary.id as u64 != base_key
            || key.id == primary.id || !is_signed_type(primary.data_type)
            || key.data_type == NativeColumnType::Other || key.storage.descending || primary.storage.descending
        {
            return Ok(None);
        }
        let key_column = key.id as u64;
        let layout = NativeRowLayout { columns: columns.iter().map(storage_column).collect(), key_columns: 2 };
        let row_layout = storage::logical_layout(&layout.columns).ok_or(CatalogError::InvalidSnapshot)?;
        Ok(Some(IndexStorage { fact, layout, row_layout, key_column }))
    }

    pub(crate) fn prepare_storage(&mut self, table: &Table, access: Access) -> Result<StorageTable, ExecutionError> {
        self.validate(table, access)?;
        let result = self.storage_table(table, access != Access::Select);
        self.failed |= result.is_err();
        result
    }

    fn storage_table(&self, table: &Table, maintain_indexes: bool) -> Result<StorageTable, ExecutionError> {
        let mut catalog = self.session.catalog().map_err(ExecutionError::Catalog)?;
        let tablet_id = catalog.require_base_storage(table, true).map_err(ExecutionError::Catalog)?;
        let mut columns = catalog.columns(table).map_err(ExecutionError::Catalog)?;
        if columns.iter().any(|column| {
            !column.visible || column.generated || column.storage.autoincrement
                || column.data_type == NativeColumnType::Other
        }) {
            return Err(ExecutionError::Catalog(CatalogError::UnsupportedTable));
        }
        columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
        let Some(key) = columns.first().filter(|column| column.key_position == 1) else {
            return Err(ExecutionError::Catalog(CatalogError::UnsupportedTable));
        };
        if !is_signed_type(key.data_type) || columns[1..].iter().any(|column| column.key_position != 0) {
            return Err(ExecutionError::Catalog(CatalogError::UnsupportedTable));
        }
        let layout = NativeRowLayout {
            columns: columns.iter().map(storage_column).collect(),
            key_columns: 1,
        };
        let row_layout = storage::logical_layout(&layout.columns)
            .ok_or(ExecutionError::Catalog(CatalogError::UnsupportedTable))?;
        let mut indexes = Vec::new();
        if maintain_indexes {
            for fact in catalog.indexes(table).map_err(ExecutionError::Catalog)? {
                let index = Self::index_storage(&catalog, fact, key.id as u64)
                    .map_err(ExecutionError::Catalog)?
                    .ok_or(ExecutionError::Catalog(CatalogError::UnsupportedTable))?;
                let slot = layout.columns.iter()
                    .position(|column| column.id == index.key_column
                        && column.data_type == index.layout.columns[0].data_type)
                    .ok_or(ExecutionError::Catalog(CatalogError::InvalidSnapshot))?;
                indexes.push((index, slot));
            }
        }
        Ok(StorageTable {
            id: table.id(), tablet_id, catalog_version: table.catalog_version(),
            table_version: table.version(), layout, row_layout, indexes,
        })
    }

    pub(crate) fn visit_storage(
        &mut self, storage: &StorageTable, selection: RowSelection,
        consume: impl FnMut(RowRef<'_>) -> Result<ControlFlow<()>, ExecutionError>,
    ) -> Result<(), ExecutionError> {
        let read = ReadStatement::new(self, None);
        let mut cursor = read.scan(storage, selection)?;
        let mut consume = consume;
        while let Some(row) = cursor.advance()? {
            if consume(row)?.is_break() { break; }
        }
        Ok(())
    }

    pub(crate) fn mutate(
        &mut self, storage: &StorageTable, operation: NativeMutation,
        before: &[Value], after: &[Value], updated_columns: &[u64],
    ) -> Result<(), ExecutionError> {
        if after.iter().zip(&storage.layout.columns).any(|(value, column)| value.is_null() && !column.nullable_for_write) {
            return Err(ExecutionError::Engine(-4235));
        }
        let before_cells = before.iter().map(write_cell).collect::<Result<Vec<_>, _>>()?;
        let after_cells = after.iter().map(write_cell).collect::<Result<Vec<_>, _>>()?;
        let request = NativeRowWrite {
            table_id: storage.id, tablet_id: storage.tablet_id, catalog_version: storage.catalog_version,
            table_version: storage.table_version, local_index: false, creating_index: false, mutation: operation,
            before: &before_cells, after: &after_cells,
            updated_columns,
        };
        check_code(write_native_row(point_adapter::statement(&mut self.inner), &request, &storage.layout))?;
        for (index, slot) in &storage.indexes {
            let old = (!before.is_empty()).then(|| [&before[*slot], &before[0]]);
            let new = (!after.is_empty()).then(|| [&after[*slot], &after[0]]);
            if old == new {
                continue;
            }
            let request = NativeRowWrite {
                table_id: index.fact.id, tablet_id: index.fact.tablet_id, catalog_version: storage.catalog_version,
                table_version: index.fact.version, local_index: true, creating_index: false, mutation: NativeMutation::Delete,
                before: &[], after: &[], updated_columns: &[],
            };
            if let Some(old) = old {
                let fields = [write_cell(old[0])?, write_cell(old[1])?];
                let delete = NativeRowWrite { before: &fields, ..request };
                check_code(write_native_row(point_adapter::statement(&mut self.inner), &delete, &index.layout))?;
            }
            if let Some(new) = new {
                let fields = [write_cell(new[0])?, write_cell(new[1])?];
                let insert = NativeRowWrite { mutation: NativeMutation::Insert, after: &fields, ..request };
                check_code(write_native_row(point_adapter::statement(&mut self.inner), &insert, &index.layout))?;
            }
        }
        Ok(())
    }

    pub(crate) fn record_failure<T>(&mut self, result: Result<T, ExecutionError>) -> Result<T, ExecutionError> {
        self.failed |= result.is_err();
        result
    }

    fn load_layout(&mut self, table: &Table) -> Result<NativeRowLayout, ExecutionError> {
        let layout = self.session.catalog().and_then(|mut catalog| {
            let columns = catalog.columns(table)?;
            let (key, payload) = row_columns(&columns).ok_or(CatalogError::UnsupportedTable)?;
            Ok(point_layout(key, payload))
        });
        self.failed |= layout.is_err();
        layout.map_err(ExecutionError::Catalog)
    }

    fn prepare_point_storage(
        &mut self, table: &Table, layout: &NativeRowLayout,
    ) -> Result<StorageTable, ExecutionError> {
        self.validate(table, Access::Select)?;
        let tablet_id = self.require_row_storage(table, layout)?;
        let row_layout = storage::logical_layout(&layout.columns).ok_or(ExecutionError::InvalidHandle)?;
        Ok(StorageTable {
            id: table.id(),
            tablet_id,
            catalog_version: table.catalog_version(),
            table_version: table.version(),
            layout: layout.clone(),
            row_layout,
            indexes: Vec::new(),
        })
    }

    fn scan(
        &mut self, table: &Table, layout: &NativeRowLayout, key: i64,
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
        &mut self, table: &Table, layout: &NativeRowLayout, tablet_id: u64, key: i64,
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
        &mut self, table: &Table, layout: &NativeRowLayout,
    ) -> Result<u64, ExecutionError> {
        let result = self.session.catalog().and_then(|mut catalog| catalog.require_row_storage(table))
            .and_then(|tablet_id| {
                if layout.columns[0].autoincrement { Err(CatalogError::UnsupportedTable) } else { Ok(tablet_id) }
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
    let Cell::Signed(key) = physical_cell(key, true)? else {
        return Err(INVALID_PHYSICAL_ROW);
    };
    if key != expected_key {
        return Err(INVALID_PHYSICAL_ROW);
    }
    let payload = match physical_cell(payload, false)? {
        Cell::Null => None,
        Cell::Bytes(bytes) => Some(bytes),
        _ => return Err(INVALID_PHYSICAL_ROW),
    };
    Ok((key, payload))
}

fn physical_cell(cell: NativePointCell<'_>, signed: bool) -> Result<Cell<'_>, ExecutionError> {
    match cell.kind {
        NativePointCellKind::Null => Ok(Cell::Null),
        NativePointCellKind::Bytes if signed => table_scan::decode_signed(cell.bytes)
            .map(Cell::Signed).ok_or(INVALID_PHYSICAL_ROW),
        NativePointCellKind::Bytes => Ok(Cell::Bytes(cell.bytes)),
        _ => Err(INVALID_PHYSICAL_ROW),
    }
}

fn is_signed_type(data_type: NativeColumnType) -> bool {
    data_type.signed_width().is_some()
}

fn signed_value_fits(data_type: NativeColumnType, value: i64) -> bool {
    data_type.signed_width().is_some_and(|width| {
        let max = (width.unsigned_max() >> 1) as i64;
        (-max - 1..=max).contains(&value)
    })
}

pub(crate) fn backfill_native_index(
    statement: &mut SavepointStatement<'_>, definition: &NativeCreateTable,
    id: u64, tablet: u64, version: i64,
) -> table_access::Result<()> {
    let check = |code| if code == 0 { Ok(()) } else { Err(table_access::Error::Engine(code)) };
    let layout = &definition.index_base_layout;
    let slot = definition.index_key_slot;
    let index = NativeRowLayout { columns: vec![layout.columns[slot].clone(), layout.columns[0].clone()], key_columns: 2 };
    let scan = ScanRequest {
        table_id: definition.index_base_id, tablet_id: definition.index_base_tablet,
        catalog_version: definition.catalog_version, table_version: definition.index_base_version,
        scan: Scan::All,
    };
    let mut code = 0;
    let mut cursor = storage::open_scan(statement, &scan, layout, &mut code);
    check(code)?;
    loop {
        let mut found = false;
        check(cursor.pin_mut().advance(&mut found))?;
        if !found {
            return Ok(());
        }
        let raw = cursor.as_ref().ok_or(table_access::Error::Unexpected)?;
        let field = |slot: usize| {
            let column = &layout.columns[slot];
            read_field(raw.cell(slot), column.data_type, column.nullable_for_read)
                .map(to_write_cell).map_err(|_| table_access::Error::InvalidData)
        };
        let cells = [field(slot)?, field(0)?];
        let request = NativeRowWrite {
            table_id: id, tablet_id: tablet, catalog_version: definition.catalog_version, table_version: version,
            local_index: true, creating_index: true, mutation: NativeMutation::Insert,
            before: &[], after: &cells, updated_columns: &[],
        };
        check(write_native_row(point_adapter::statement(statement), &request, &index))?;
    }
}

fn write_cell(value: &Value) -> Result<NativeWriteCell<'_>, ExecutionError> {
    let cell = Cell::try_from(value.as_ref()).map_err(|_| ExecutionError::InvalidHandle)?;
    Ok(to_write_cell(cell))
}

fn to_write_cell(cell: Cell<'_>) -> NativeWriteCell<'_> {
    let (kind, integer, bytes) = match cell {
        Cell::Null => (NativeWriteCellKind::Null, 0, &[][..]),
        Cell::Signed(integer) => (NativeWriteCellKind::Signed, integer, &[][..]),
        Cell::Bytes(bytes) => (NativeWriteCellKind::Bytes, 0, bytes),
    };
    NativeWriteCell { kind, integer, bytes }
}

fn read_field(
    cell: NativePointCell<'_>, data_type: NativeColumnType, nullable: bool,
) -> Result<Cell<'_>, ExecutionError> {
    let cell = physical_cell(cell, is_signed_type(data_type))?;
    match (cell, data_type) {
        (Cell::Null, _) if nullable => Ok(cell),
        (Cell::Signed(value), ty) if signed_value_fits(ty, value) => Ok(cell),
        (Cell::Bytes(_), NativeColumnType::Varbinary) => Ok(cell),
        (Cell::Bytes(bytes), NativeColumnType::Utf8mb4GeneralCi) =>
            std::str::from_utf8(bytes).map(|_| cell).map_err(|_| INVALID_PHYSICAL_ROW),
        _ => Err(INVALID_PHYSICAL_ROW),
    }
}

fn decode_value(
    cell: NativePointCell<'_>, data_type: NativeColumnType, nullable: bool,
) -> Result<ValueRef<'_>, ExecutionError> {
    Ok(match read_field(cell, data_type, nullable)? {
        Cell::Null => ValueRef::Null,
        Cell::Signed(value) => ValueRef::Signed(value),
        Cell::Bytes(bytes) if data_type == NativeColumnType::Utf8mb4GeneralCi =>
            ValueRef::Text(bytes, TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit)),
        Cell::Bytes(bytes) => ValueRef::Binary(bytes),
    })
}

fn check_code(code: i32) -> Result<(), ExecutionError> {
    if code == 0 { Ok(()) } else { Err(ExecutionError::Engine(code)) }
}

fn transaction_error(error: transactions::Error) -> ExecutionError {
    if error == transactions::Error::Unexpected {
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

    #[test]
    fn projected_values_check_smallint_width_and_preserve_binary_and_text_bytes() {
        fn bytes(value: &[u8]) -> NativePointCell<'_> {
            NativePointCell { kind: NativePointCellKind::Bytes, bytes: value }
        }
        let smallint = NativeColumnType::Signed16;
        let binary = NativeColumnType::Varbinary;
        let text_type = NativeColumnType::Utf8mb4GeneralCi;
        assert_eq!(decode_value(bytes(&(-32_768_i64).to_ne_bytes()), smallint, false),
            Ok(ValueRef::Signed(-32_768)));
        assert_eq!(decode_value(bytes(&32_768_i64.to_ne_bytes()), smallint, false), Err(INVALID_PHYSICAL_ROW));
        assert_eq!(decode_value(bytes(b""), binary, true), Ok(ValueRef::Binary(b"")));
        let null = NativePointCell { kind: NativePointCellKind::Null, bytes: b"" };
        assert_eq!(decode_value(null, binary, true), Ok(ValueRef::Null));
        let text = "É ".as_bytes();
        let decoded = decode_value(bytes(text), text_type, true).unwrap();
        assert!(matches!(decoded, ValueRef::Text(original, _) if original == text));
        assert_eq!(decode_value(bytes(b"\xff"), text_type, true), Err(INVALID_PHYSICAL_ROW));
    }
}
