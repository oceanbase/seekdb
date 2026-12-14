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

//! Engine-backed transactions and savepoints shared by catalog and SQL clients.

mod bridge;
pub mod snapshot_pin;

use bridge::ffi;
pub use ffi::{ILocalTransaction, StatementHandle};
use cxx::UniquePtr;
use std::pin::Pin;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidArgument,
    Unexpected,
    TransactionUnusable,
    Engine(i32),
}

impl Error {
    pub fn code(self) -> i32 {
        match self {
            Self::Engine(code) => code,
            Self::InvalidArgument => -4002,
            Self::Unexpected => -4016,
            Self::TransactionUnusable => -4109,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn checked(code: i32) -> Result<()> {
    if code == 0 { Ok(()) } else { Err(Error::Engine(code)) }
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
    /// Open at the engine's initial snapshot. A zero deadline selects its default.
    pub fn open(read_only: bool, deadline: i64) -> Result<Self> {
        Ok(Self { engine: open_transaction(read_only, deadline)?, unusable: false })
    }

    pub fn current_statement(&mut self) -> Result<Pin<&mut StatementHandle>> {
        self.check_usable()?;
        Ok(self.engine.pin_mut().statement())
    }

    /// The stream dispatcher joins plugin workers before the owner advances or ends.
    pub fn descriptor(&self) -> *mut ILocalTransaction {
        self.engine.descriptor()
    }

    /// Begin with an absolute engine deadline in microseconds.
    pub fn begin(deadline: i64) -> Result<Self> {
        if deadline <= 0 {
            return Err(Error::InvalidArgument);
        }
        Self::open(false, deadline)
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
    pub fn statement(&mut self) -> Result<Pin<&mut StatementHandle>> {
        self.check_usable()?;
        checked(self.engine.pin_mut().refresh_statement())?;
        Ok(self.engine.pin_mut().statement())
    }

    pub fn savepoint_statement(&mut self) -> Result<SavepointStatement<'_>> {
        self.savepoint_statement_before(0)
    }

    /// A positive deadline also bounds the snapshot and storage calls of this statement.
    pub fn savepoint_statement_before(&mut self, deadline: i64) -> Result<SavepointStatement<'_>> {
        self.check_usable()?;
        checked(self.engine.pin_mut().start_savepoint_statement(deadline))?;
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
    pub fn handle(&mut self) -> Pin<&mut StatementHandle> {
        self.transaction.engine.pin_mut().statement()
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

fn open_transaction(read_only: bool, deadline: i64) -> Result<UniquePtr<ffi::EngineTransaction>> {
    let mut code = 0;
    let tx = ffi::begin_transaction(read_only, deadline, &mut code);
    checked(code)?;
    if tx.is_null() {
        return Err(Error::Unexpected);
    }
    Ok(tx)
}
