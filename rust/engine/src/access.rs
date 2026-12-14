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

//! Row access shared by SQL and KV. A statement can span several tablets.

use std::sync::Arc;

use crate::{
    Isolation, LockRelease, Mutation, Statement, StorageEngine, TabletError, TabletId,
    TabletRead, Transaction, TransactionError, WriteTarget,
};

/// Pin a read view without exposing the transaction reader or physical leases.
#[derive(Clone)]
pub struct Snapshot(pub(super) transaction::Snapshot);

impl Snapshot {
    pub fn version(&self) -> u64 {
        self.0.version()
    }

    /// Index catch-up needs only the keys changed in (earlier, self].
    /// Multiple versions of the same key are consecutive.
    pub fn committed_keys_since(
        &self,
        earlier: &Snapshot,
        tablet: TabletId,
    ) -> Result<impl Iterator<Item = Result<Arc<[u8]>, TransactionError>>, TransactionError> {
        let changes = self.0.committed_rows_since(&earlier.0, tablet)?;
        Ok(changes.map(|change| change.map(|row| row.key)))
    }
}

#[derive(Debug)]
pub enum WriteError {
    Tablet(TabletError),
    /// The owner may have already released the lock by the time we register.
    Conflict(Option<LockRelease>),
}

impl StorageEngine {
    pub fn begin(
        &self,
        isolation: Isolation,
        read_only: bool,
    ) -> Result<Transaction, TransactionError> {
        self.engine.begin(isolation, read_only)
    }

    pub fn begin_client_transaction(
        &self,
        isolation: Isolation,
        read_only: bool,
        deadline: Option<std::time::Instant>,
        client_id: u32,
        explicit: bool,
    ) -> Result<Transaction, TransactionError> {
        match deadline {
            Some(deadline) => self
                .engine
                .begin_for_client_until(isolation, read_only, deadline, client_id, explicit),
            None => self.engine.begin(isolation, read_only),
        }
    }

    pub fn update_idle_isolation(
        &self,
        tx: &mut Transaction,
        isolation: Isolation,
    ) -> Result<(), TransactionError> {
        self.engine.update_idle_isolation(tx, isolation)
    }

    /// Undo the operation on failure without ending the caller's transaction.
    pub fn with_savepoint<T, E: From<TransactionError>>(
        &self,
        tx: &Transaction,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let point = self.engine.savepoint(tx)?;
        let result = operation();
        if result.is_err() {
            self.engine.rollback_to(tx, &point)?;
        }
        self.engine.release_savepoint(tx, &point)?;
        result
    }

    pub fn savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<(), TransactionError> {
        self.engine.savepoint_named(tx, name)
    }

    pub fn rollback_to_named(&self, tx: &Transaction, name: &[u8]) -> Result<(), TransactionError> {
        self.engine.rollback_to_named(tx, name)
    }

    pub fn release_savepoint_named(
        &self,
        tx: &Transaction,
        name: &[u8],
    ) -> Result<(), TransactionError> {
        self.engine.release_savepoint_named(tx, name)
    }

    pub fn abort(&self, tx: &Transaction) -> Result<(), TransactionError> {
        self.engine.abort(tx)
    }

    pub fn snapshot(&self, tx: Option<&Transaction>) -> Result<Snapshot, TransactionError> {
        self.engine.snapshot(tx).map(Snapshot)
    }

    pub fn allocate_object_id(&self) -> Result<std::num::NonZeroU64, TransactionError> {
        self.engine.allocate_object_id()
    }

    /// Validate a catalog reference against the current physical tablet view.
    pub fn validate_tablet(&self, tablet: TabletId) -> Result<(), TabletError> {
        self.tablets.pin(tablet).map(drop)
    }

    pub fn read(
        &self,
        tablet: TabletId,
        snapshot: &Snapshot,
        columns: Option<&[u32]>,
    ) -> Result<TabletRead, TabletError> {
        match columns {
            Some(ids) => self.tablets.pin_columns(tablet, &snapshot.0, ids),
            None => self.tablets.pin_read(tablet, &snapshot.0),
        }
    }

    pub fn begin_statement(&self, tx: &Transaction) -> Result<Statement, TransactionError> {
        self.engine.begin_statement(tx)
    }

    pub fn statement_snapshot(&self, statement: &Statement) -> Result<Snapshot, TransactionError> {
        self.engine.statement_snapshot(statement).map(Snapshot)
    }

    pub fn end_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<(), TransactionError> {
        self.engine.end_statement(tx, statement, rollback)
    }

    pub fn refresh_retry_snapshot(&self, tx: &Transaction) -> Result<(), TransactionError> {
        self.engine.refresh_retry_snapshot(tx)
    }

    /// Stage one mutation without subscribing to lock release.
    pub fn write_in_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        if mutation.is_insert() {
            self.tablets
                .insert_batch(&self.engine, tx, statement, target, &[mutation])
        } else {
            self.engine
                .write_statement_batch(tx, statement, target, &[mutation])
                .map_err(TabletError::Transaction)
        }
    }

    /// Execute one mutation as a complete statement in an existing transaction.
    pub fn write(
        &self,
        tx: &Transaction,
        target: impl Into<WriteTarget>,
        mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        let statement = self.begin_statement(tx).map_err(TabletError::Transaction)?;
        let result = self.write_in_statement(tx, &statement, target.into(), mutation);
        self.end_statement(tx, &statement, result.is_err())
            .map_err(TabletError::Transaction)?;
        result
    }

    /// The caller owns the statement boundary and decides whether to retry.
    /// Register interest in a blocker while the exact key and statement are live.
    pub fn write_or_watch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
    ) -> Result<(), WriteError> {
        match self.write_in_statement(tx, statement, target, mutation) {
            Err(TabletError::Transaction(TransactionError::Conflict)) => {
                let release = self
                    .engine
                    .watch_statement_write_blocker(tx, statement, target, &[mutation.key()])
                    .map_err(|e| WriteError::Tablet(TabletError::Transaction(e)))?;
                Err(WriteError::Conflict(release))
            }
            result => result.map_err(WriteError::Tablet),
        }
    }
}
