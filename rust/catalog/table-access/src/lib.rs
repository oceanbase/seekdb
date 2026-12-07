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

//! Transactional reads and writes of internal tables.

mod bridge;
pub mod catalog;
mod catalog_bootstrap;
pub mod catalog_insert;
mod catalog_publication;
mod catalog_refresh;
mod catalog_replay;
mod ddl_tasks;
pub mod definitions;
pub mod grants;
pub mod layout;
pub mod lock_catalog;
pub mod partitions;
pub mod physical;
mod read;
pub mod relations;
pub mod schema_versions;
mod snapshot_pin;
pub mod table_create;
pub mod tables;
pub mod timezone;
mod vector_catalog;
pub mod vector_tasks;
mod freeze;
mod watermark;

pub use read::{read_transaction, CatalogTable, PrimaryKey, ProjectedRow, ReadStatement};

/// Cross-crate CXX access for the physical point-row adapter.
#[doc(hidden)]
pub mod point_adapter {
    use std::pin::Pin;

    pub use crate::bridge::ffi::EngineStatement;
    use crate::SavepointStatement;

    pub fn statement<'a>(owner: &'a mut SavepointStatement<'_>) -> Pin<&'a mut EngineStatement> {
        owner.as_storage().engine
    }
}

use std::marker::PhantomData;
use std::pin::Pin;

use bridge::ffi;
use cxx::UniquePtr;

pub use watermark::{
    applied_scn, minimum_dependent_lsn, parse_watermark, persist_minimum_lsn, publish_applied_scn,
    renew_watermark,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Engine(i32),
    InvalidData,
    InvalidArgument,
    OutOfMemory,
    Unexpected,
    NullValue,
    Unsupported,
    EndOfIteration,
    TruncatedWrongValue,
    SchemaHistoryEmpty,
    TransactionUnusable,
    TableNotExist,
}

impl Error {
    /// Engine and catalog diagnostics reported to internal and SQL callers.
    pub fn code(self) -> i32 {
        match self {
            Self::Engine(code) => code,
            Self::InvalidArgument => -4002,
            Self::OutOfMemory => -4013,
            Self::Unexpected => -4016,
            Self::InvalidData => -4070,
            Self::NullValue => -4152,
            Self::Unsupported => -4007,
            Self::EndOfIteration => -4008,
            Self::TruncatedWrongValue => -5222,
            Self::SchemaHistoryEmpty => -5489,
            Self::TransactionUnusable => -4109,
            Self::TableNotExist => -5019,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn checked(code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::Engine(code))
    }
}

/// One storage statement. Its owner supplies the snapshot and controls rollback.
pub struct Statement<'txn> {
    engine: Pin<&'txn mut ffi::EngineStatement>,
}

/// A lock belongs to the transaction until its owner releases it. The returned
/// view of the physical row cannot outlive the statement that acquired it.
pub struct LockedCell<'stmt> {
    row: UniquePtr<ffi::EngineCell>,
    _statement: PhantomData<&'stmt mut ()>,
}

/// Values explicitly supplied for a physical catalog tuple.
#[derive(Clone, Copy, PartialEq)]
enum FieldValue<'a> {
    Null,
    Integer(i64),
    Unsigned(u64),
    DecimalInteger(i64),
    TimestampMicros(i64),
    Bytes(&'a [u8]),
}

impl<'a> From<(&'a str, FieldValue<'a>)> for ffi::WriteField<'a> {
    fn from((name, value): (&'a str, FieldValue<'a>)) -> Self {
        let (kind, integer, unsigned_value, bytes): (_, _, _, &[u8]) = match value {
            FieldValue::Null => (ffi::CellKind::Null, 0, 0, &[]),
            FieldValue::Integer(n) => (ffi::CellKind::Integer, n, 0, &[]),
            FieldValue::Unsigned(n) => (ffi::CellKind::Unsigned, 0, n, &[]),
            FieldValue::DecimalInteger(n) => (ffi::CellKind::DecimalInteger, n, 0, &[]),
            FieldValue::TimestampMicros(t) => (ffi::CellKind::Timestamp, t, 0, &[]),
            FieldValue::Bytes(bytes) => (ffi::CellKind::Bytes, 0, 0, bytes),
        };
        Self {
            name,
            kind,
            integer,
            unsigned_value,
            bytes,
        }
    }
}

impl Statement<'_> {
    // Setup or rollback failures are distinct from the operation's error. In
    // particular, a failed rollback cannot authorize replay of the operation.
    fn savepoint_attempt<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<Result<T>> {
        let mut savepoint = 0;
        checked(self.engine.as_mut().create_savepoint(&mut savepoint))?;
        let result = work(self);
        if result.is_err() {
            checked(self.engine.as_mut().rollback_to_savepoint(savepoint))?;
        }
        Ok(result)
    }

    pub(crate) fn with_savepoint<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.savepoint_attempt(work)?
    }

    // A conflicting insert or update may have used a stale observation. Replay
    // once after a successful rollback and a fresh snapshot in the same transaction.
    fn retry_stale_write_once<T>(
        &mut self,
        mut work: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<T> {
        const DUPLICATE_KEY: i32 = -5024;
        const TRANSACTION_SET_VIOLATION: i32 = -6001;
        let result = self.savepoint_attempt(&mut work)?;
        if matches!(
            result,
            Err(Error::Engine(DUPLICATE_KEY | TRANSACTION_SET_VIOLATION))
        ) {
            let mut renewed = false;
            checked(self.engine.as_mut().renew_snapshot_for_retry(&mut renewed))?;
            if renewed {
                return self.with_savepoint(work);
            }
        }
        result
    }

    /// Insert one complete physical tuple at the caller's snapshot. The caller
    /// supplies the published layout version and any associated index tuples.
    fn insert_tuple<const N: usize>(
        &mut self,
        table: CatalogTable,
        version: i64,
        fields: [(&str, FieldValue<'_>); N],
    ) -> Result<()> {
        let fields = fields.map(Into::into);
        checked(
            self.engine
                .as_mut()
                .insert_tuple(table as u64, version, &fields),
        )
    }

    /// Delete one tuple using its complete physical before image.
    fn delete_tuple<const N: usize>(
        &mut self,
        table: CatalogTable,
        version: i64,
        fields: [(&str, FieldValue<'_>); N],
    ) -> Result<()> {
        let fields = fields.map(Into::into);
        checked(
            self.engine
                .as_mut()
                .delete_tuple(table as u64, version, &fields),
        )
    }

    /// Update an existing tuple from its complete before and after images.
    fn update_tuple<const N: usize>(
        &mut self,
        table: CatalogTable,
        version: i64,
        columns: [(&str, FieldValue<'_>, FieldValue<'_>); N],
    ) -> Result<()> {
        let before = columns.map(|(name, value, _)| (name, value).into());
        let after = columns.map(|(name, _, value)| (name, value).into());
        let changed: Vec<_> = columns
            .iter()
            .filter(|(_, before, after)| before != after)
            .map(|(name, _, _)| ffi::ColumnName { name })
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        checked(
            self.engine
                .as_mut()
                .update_tuple(table as u64, version, &before, &after, &changed),
        )
    }

    /// Read within the current write transaction and statement snapshot.
    pub fn reader(&self) -> ReadStatement<'_> {
        ReadStatement::new(self.engine.as_ref().get_ref())
    }

    /// Lock existing integer primary keys using this statement's snapshot and deadline.
    /// A conflict is returned to the transaction owner before it publishes any rows.
    pub fn lock_integer_keys<const N: usize>(
        &mut self,
        table: CatalogTable,
        keys: &[[i64; N]],
    ) -> Result<()> {
        if N == 0 {
            return Err(Error::InvalidArgument);
        }
        if keys.is_empty() {
            return Ok(());
        }
        let version = self
            .reader()
            .get_key(
                CatalogTable::TableDefinitions,
                PrimaryKey::Integer(table as i64),
                &["schema_version"],
                |row| row.integer(0)?.ok_or(Error::NullValue),
            )?
            .ok_or(Error::InvalidData)?;
        checked(self.engine.as_mut().lock_integer_keys(
            table as u64,
            version,
            N,
            keys.as_flattened(),
        ))
    }

    /// Publish a positive integer floor. Equal or higher values need only a read.
    /// Lock an existing cell before replacing it, or insert it when absent.
    /// Storage conflicts are returned to the transaction owner.
    pub fn advance_integer(
        &mut self,
        table: &str,
        row_id: i64,
        column: &str,
        minimum: i64,
    ) -> Result<()> {
        if row_id <= 0 || minimum <= 0 {
            return Err(Error::InvalidArgument);
        }
        let mut code = 0;
        let mut row = self
            .engine
            .as_mut()
            .find_cell(table, row_id, column, &mut code);
        checked(code)?;
        if row.is_null() {
            return Err(Error::Unexpected);
        }
        if row.present() {
            if row.value_is_null() {
                return Err(Error::InvalidData);
            }
            let value = row.value_bytes();
            if value.first() == Some(&b'+') {
                return Err(Error::InvalidData);
            }
            let old: i64 = std::str::from_utf8(value)
                .ok()
                .and_then(|v| v.parse().ok())
                .ok_or(Error::InvalidData)?;
            if old >= minimum {
                return Ok(());
            }
            checked(row.pin_mut().lock_for_update())?;
        }
        checked(row.pin_mut().replace_bytes(minimum.to_string().as_bytes()))
    }

    /// Find a unique cell by its table and column across the logical table's
    /// rows. A missing cell or an ambiguous match leaves the table untouched.
    pub fn lock_unique_cell(&mut self, table: &str, column: &str) -> Result<LockedCell<'_>> {
        let mut code = 0;
        let row = self
            .engine
            .as_mut()
            .lock_unique_cell(table, column, &mut code);
        LockedCell::from_engine(row, code)
    }

    /// Borrow an existing physical core row under its complete key.
    pub fn lock_cell(&mut self, table: &str, row_id: i64, column: &str) -> Result<LockedCell<'_>> {
        let mut code = 0;
        let row = self
            .engine
            .as_mut()
            .lock_cell(table, row_id, column, &mut code);
        LockedCell::from_engine(row, code)
    }
}

impl LockedCell<'_> {
    fn from_engine(row: UniquePtr<ffi::EngineCell>, code: i32) -> Result<Self> {
        checked(code)?;
        if row.is_null() {
            return Err(Error::Unexpected);
        }
        Ok(Self {
            row,
            _statement: PhantomData,
        })
    }

    pub fn value(&self) -> Option<&[u8]> {
        (!self.row.value_is_null()).then(|| self.row.value_bytes())
    }

    pub fn replace(self, value: &[u8]) -> Result<()> {
        let mut row = self.row;
        checked(row.pin_mut().replace_bytes(value))
    }
}

/// Run one statement in a new write transaction. Publish its result only after
/// commit. Errors roll the transaction back. Existing statements call the
/// operation directly and leave completion to their owner.
pub fn write_transaction<T>(work: impl FnOnce(&mut Statement<'_>) -> Result<T>) -> Result<T> {
    with_transaction(false, 0, |engine| work(&mut Statement { engine }))
}

/// An internal write transaction that can span multiple statements. Dropping
/// its owner before completion rolls back through the physical engine.
pub struct WriteTransaction {
    engine: UniquePtr<ffi::EngineTransaction>,
    unusable: bool,
}

/// Exclusive access to an engine statement delimited by an implicit savepoint.
/// Dropping an unfinished statement rolls back its writes.
pub struct SavepointStatement<'txn> {
    transaction: &'txn mut WriteTransaction,
    closed: bool,
}

impl WriteTransaction {
    /// Begin with an absolute engine deadline in microseconds.
    pub fn begin(deadline: i64) -> Result<Self> {
        if deadline <= 0 {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            engine: open_transaction(false, deadline)?,
            unusable: false,
        })
    }

    /// Start a transaction associated with a connection and a relative timeout.
    pub fn begin_for_connection(connection_id: u32, timeout_us: i64) -> Result<Self> {
        let mut code = 0;
        let engine = ffi::begin_connected_transaction(connection_id, timeout_us, &mut code);
        checked(code)?;
        if engine.is_null() {
            return Err(Error::Unexpected);
        }
        Ok(Self {
            engine,
            unusable: false,
        })
    }

    /// Take a fresh read-committed snapshot after prior work has finished.
    pub fn statement(&mut self) -> Result<Statement<'_>> {
        self.check_usable()?;
        checked(self.engine.pin_mut().refresh_statement())?;
        Ok(Statement {
            engine: self.engine.pin_mut().statement(),
        })
    }

    pub fn savepoint_statement(&mut self) -> Result<SavepointStatement<'_>> {
        self.check_usable()?;
        checked(self.engine.pin_mut().start_savepoint_statement())?;
        Ok(SavepointStatement {
            transaction: self,
            closed: false,
        })
    }

    pub fn commit(mut self) -> Result<()> {
        self.check_usable()?;
        checked(self.engine.pin_mut().finish(true))
    }

    pub fn rollback(mut self) -> Result<()> {
        checked(self.engine.pin_mut().finish(false))
    }

    fn check_usable(&self) -> Result<()> {
        if self.unusable {
            return Err(Error::TransactionUnusable);
        }
        Ok(())
    }
}

impl SavepointStatement<'_> {
    pub fn finish(mut self, succeeded: bool) -> Result<()> {
        self.finish_inner(succeeded)
    }

    /// Borrow the same snapshot and write marker for internal table operations.
    pub fn as_storage(&mut self) -> Statement<'_> {
        Statement {
            engine: self.transaction.engine.pin_mut().statement(),
        }
    }

    fn finish_inner(&mut self, succeeded: bool) -> Result<()> {
        self.closed = true;
        let code = self
            .transaction
            .engine
            .pin_mut()
            .finish_savepoint_statement(succeeded);
        self.transaction.unusable |= code != 0;
        checked(code)
    }
}

impl Drop for SavepointStatement<'_> {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.finish_inner(false);
        }
    }
}

fn with_transaction<T>(
    read_only: bool,
    deadline: i64,
    work: impl FnOnce(Pin<&mut ffi::EngineStatement>) -> Result<T>,
) -> Result<T> {
    let mut tx = open_transaction(read_only, deadline)?;
    let result = work(tx.pin_mut().statement());
    let finish = checked(tx.pin_mut().finish(!read_only && result.is_ok()));
    result.and_then(|value| finish.map(|()| value))
}

fn open_transaction(read_only: bool, deadline: i64) -> Result<UniquePtr<ffi::EngineTransaction>> {
    let mut code = 0;
    let tx = ffi::begin_transaction(read_only, deadline, &mut code);
    checked(code)?;
    if tx.is_null() {
        return Err(Error::Unexpected);
    }
    Ok(tx)
}

/// Retry only the snapshot read and lock acquisition. Delivery can mutate the scheduler
/// and is invoked once, with all row locks held, before ending the owned transaction.
fn read_for_update<T>(
    mut lock: impl FnMut(&mut Statement<'_>) -> Result<T>,
    deliver: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    const ROW_LOCK_CONFLICT: i32 = -6005;
    let mut deadline = 0;
    let mut delay_ms = 1;
    loop {
        let mut tx = open_transaction(false, deadline)?;
        let engine = tx.pin_mut().statement();
        deadline = engine.deadline_micros();
        match lock(&mut Statement { engine }) {
            Ok(rows) => {
                let delivered = deliver(rows);
                let finish = checked(tx.pin_mut().finish(true));
                return delivered.and(finish);
            }
            Err(Error::Engine(ROW_LOCK_CONFLICT)) => {
                checked(tx.pin_mut().finish(false))?;
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                delay_ms = (delay_ms + 1).min(10);
            }
            Err(error) => {
                let _ = tx.pin_mut().finish(false);
                return Err(error);
            }
        }
    }
}
