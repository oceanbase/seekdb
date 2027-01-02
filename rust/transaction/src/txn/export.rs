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

//! Only the committed read frontier is transferable. The importing
//! transaction always supplies its own locks, visibility and write sequence.

use super::{Arc, Engine, Error, Isolation, Outcome, Result, Snapshot, SnapshotReservation, Transaction, TxId};

pub(super) struct Export {
    pin: Arc<SnapshotReservation>,
    database: u32,
    isolation: Isolation,
    read_only: bool,
}

pub enum SnapshotImport {
    Installed,
    Missing,
    AlreadyStarted,
    DifferentDatabase,
    NotSerializable,
    ReadOnlySource,
}

impl Engine {
    pub fn export_snapshot(&self, tx: &Transaction, snapshot: &Snapshot, database: u32) -> Result<usize> {
        self.reader.check_owner(&tx.owner)?;
        // An export owns a pin until decision, including read-only commits.
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        self.reader.validate_snapshot(&state, snapshot)?;
        if snapshot.view.transaction.is_none_or(|own| own.tx != tx.id) {
            return Err(Error::InvalidSnapshot);
        }
        let exports = state.snapshots.exports.entry(tx.id).or_default();
        exports.push(Export {
            pin: Arc::clone(&snapshot._reservation),
            database,
            isolation: tx.isolation,
            read_only: tx.is_read_only(),
        });
        Ok(exports.len())
    }

    pub fn import_snapshot(
        &self, tx: &Transaction, database: u32, owner: TxId, ordinal: usize,
    ) -> Result<SnapshotImport> {
        use SnapshotImport::*;
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        // The decision path holds the write side while retiring exports.
        // Clone the reservation before allowing the exporter to finish.
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active { return Err(Error::Finished); }
        let mut read = entry.read_state();
        if read.reservation.is_some() || entry.current_sequence() != 0 || tx.id_is_exposed()
            || tx.isolation == Isolation::ReadCommitted {
            return Ok(AlreadyStarted);
        }
        let Some(source) = state.snapshots.exports.get(&owner)
            .and_then(|exports| exports.get(ordinal.checked_sub(1)?)) else { return Ok(Missing) };
        if tx.isolation == Isolation::Serializable {
            if source.isolation != Isolation::Serializable { return Ok(NotSerializable); }
            if source.read_only && !tx.is_read_only() { return Ok(ReadOnlySource); }
        }
        if source.database != database { return Ok(DifferentDatabase); }
        if let Some(tracking) = &entry.workspace().serial {
            if !tracking.pin_from(owner) { return Ok(Missing); }
        }
        read.reservation = Some(Arc::clone(&source.pin));
        Ok(Installed)
    }
}
