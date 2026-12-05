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

use crate::native_bridge::ffi::{NativePointLayout, NativeScanRow, NativeTransaction, start_native_transaction};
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
    inner: UniquePtr<NativeTransaction>,
}

pub struct Statement<'txn, 'session> {
    transaction: &'txn mut ActiveTransaction,
    session: &'session Session,
    failed: bool,
    closed: bool,
}

pub struct Row<'statement> {
    inner: UniquePtr<NativeScanRow>,
    // The scan holds an MVCC read context owned by its transaction.
    _statement: std::marker::PhantomData<&'statement mut ()>,
}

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
        let mut code = 0;
        let inner = start_native_transaction(session.connection_id(), timeout_us, &mut code);
        check_code(code)?;
        if inner.is_null() {
            return Err(ExecutionError::InvalidHandle);
        }
        Ok(Self { inner })
    }

    pub(crate) fn statement<'txn, 'session>(
        &'txn mut self, session: &'session Session,
    ) -> Result<Statement<'txn, 'session>, ExecutionError> {
        check_code(self.inner.pin_mut().start_statement())?;
        Ok(Statement { transaction: self, session, failed: false, closed: false })
    }

    pub(crate) fn commit(mut self) -> Result<(), ExecutionError> {
        check_code(self.inner.pin_mut().commit())
    }

    pub(crate) fn rollback(mut self) -> Result<(), ExecutionError> {
        check_code(self.inner.pin_mut().rollback())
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
        let code = self.transaction.inner.pin_mut().insert(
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
        let mut matched = 0;
        let mut changed = false;
        let code = self.transaction.inner.pin_mut().update(
            table.id(), table.catalog_version(), table.version(), tablet_id, layout, key,
            payload.is_some(), payload.unwrap_or_default(), &mut matched, &mut changed,
        );
        self.failed |= code != 0;
        check_code(code)?;
        Ok((matched as u64, changed))
    }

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
        let mut code = 0;
        let inner = self.transaction.inner.pin_mut().get(
            table.id(), table.catalog_version(), table.version(), tablet_id, layout, key, &mut code,
        );
        self.failed |= code != 0;
        check_code(code)?;
        Ok((!inner.is_null()).then_some(Row { inner, _statement: std::marker::PhantomData }))
    }

    pub fn finish(mut self) -> Result<(), ExecutionError> {
        self.closed = true;
        check_code(self.transaction.inner.pin_mut().finish_statement(!self.failed))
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

impl Drop for Statement<'_, '_> {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.transaction.inner.pin_mut().finish_statement(false);
        }
    }
}

impl Row<'_> {
    pub fn key(&self) -> i64 {
        self.inner.key()
    }

    pub fn payload(&self) -> Option<&[u8]> {
        (!self.inner.payload_is_null()).then(|| self.inner.payload())
    }
}

fn check_code(code: i32) -> Result<(), ExecutionError> {
    if code == 0 { Ok(()) } else { Err(ExecutionError::Engine(code)) }
}
