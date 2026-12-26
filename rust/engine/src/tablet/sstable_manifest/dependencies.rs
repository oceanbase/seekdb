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

//! A dependency is an edge from a transaction to one SSTable root. Only
//! unresolved decisions require live pins. The checkpoint archives a final
//! decision and its undo ranges before releasing that pin. An old reader
//! retains its own pin even after removal of the last persistent edge.
use super::*;
use crate::kv::{Range, Snapshot, Transaction};
use transaction::{PhysicalTxPin, TxId};

type Decision = Arc<PhysicalTxPin>;
type Edge = [u8; 25];

fn prefix(kind: Key, id: TxId) -> [u8; 9] {
    let mut key = [kind as u8; 9];
    key[1..].copy_from_slice(&id.0.to_be_bytes());
    key
}

fn edge(id: TxId, table: &PinnedTable) -> Edge {
    let mut k = [0; 25];
    k[..9].copy_from_slice(&prefix(Key::Dependency, id));
    let (index, generation) = identity(table.reference());
    k[9..17].copy_from_slice(&index.to_be_bytes());
    k[17..].copy_from_slice(&generation.to_be_bytes());
    k
}

fn sequence(value: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(
        value.try_into().map_err(|_| Error::Corrupt)?,
    ))
}

#[derive(Default)]
pub(super) struct Dependencies(BTreeMap<TxId, Decision>);

impl Dependencies {
    pub fn recover(snapshot: &Snapshot, reader: &transaction::Reader) -> Result<Self> {
        let mut result = Self::default();
        for entry in snapshot.scan(Key::Pending.range())? {
            let (k, v) = entry?;
            let id = TxId(u64::from_be_bytes(
                k[1..].try_into().map_err(|_| Error::Corrupt)?,
            ));
            let pin = reader
                .pin_pending_transaction(id, sequence(&v)?)
                .map_err(|_| Error::Corrupt)?;
            result.0.insert(id, Arc::new(pin));
        }
        Ok(result)
    }

    pub fn bind_cached(&self, table: &PinnedTable) -> Result<()> {
        table
            .bind_decisions(|id, _| {
                self.0
                    .get(&id)
                    .cloned()
                    .ok_or(transaction::Error::ReplayIncomplete)
            })
            .map_err(|_| Error::Corrupt)
    }

    pub fn apply(&mut self, changes: Changes) {
        for id in changes.removed {
            self.0.remove(&id);
        }
        self.0.extend(changes.added.0);
    }
}

impl Store {
    pub(super) fn bind_table(&self, table: &PinnedTable) -> Result<()> {
        let snapshot = self.metadata.snapshot()?;
        let mut pins = BTreeMap::new();
        for (id, seq) in table.pending_writes() {
            let stored = snapshot.get(&edge(id, table))?.ok_or(Error::Corrupt)?;
            if sequence(&stored)? != seq {
                return Err(Error::Corrupt);
            }
            let active = self.read_state()?.dependencies.0.get(&id).cloned();
            let pin = if let Some(pin) = active {
                pin
            } else {
                let bytes = read_decision(&snapshot, id)?;
                Arc::new(PhysicalTxPin::restore(id, seq, &bytes).map_err(|_| Error::Corrupt)?)
            };
            pins.insert(id, pin);
        }
        table
            .bind_decisions(|id, _| pins.remove(&id).ok_or(transaction::Error::ReplayIncomplete))
            .map_err(|_| Error::Corrupt)
    }

    pub(crate) fn commit_checkpoint(
        &self,
        records: &transaction::CheckpointRecords,
        write: impl FnOnce(&mut Transaction<'_>) -> crate::kv::Result<()>,
    ) -> Result<()> {
        // Only decisions with pending rows need to serialize with manifest
        // replacement. The usual checkpoint needs no publication lock.
        let archive = !self.read_state()?.dependencies.0.is_empty()
            && records.final_decisions().next().is_some();
        let _publication = archive.then(|| self.publication()).transpose()?;
        let mut txn = self.metadata.begin()?;
        write(&mut txn)?;
        let mut released = Vec::new();
        if archive {
            for (id, bytes) in records.final_decisions() {
                if self.read_state()?.dependencies.0.contains_key(&id) {
                    if !txn.delete(&prefix(Key::Pending, id))? {
                        return Err(Error::Corrupt);
                    }
                    let value = transaction::CheckpointRecords::seal_decision(bytes);
                    for (i, chunk) in value.chunks(CHUNK).enumerate() {
                        txn.put(&chunk_key(id, i), chunk)?;
                    }
                    released.push(id);
                }
            }
        }
        txn.commit()?;
        if !released.is_empty() {
            let mut state = self.write_state()?;
            for id in released {
                state.dependencies.0.remove(&id);
            }
        }
        Ok(())
    }
}

const CHUNK: usize = 128 * 1024;

fn chunk_key(id: TxId, index: usize) -> Vec<u8> {
    [
        &prefix(Key::Decision, id)[..],
        &(index as u64).to_be_bytes(),
    ]
    .concat()
}

fn read_decision(snapshot: &Snapshot, id: TxId) -> Result<Vec<u8>> {
    let mut value = Vec::new();
    for entry in snapshot.scan(Range::prefix(&prefix(Key::Decision, id)))? {
        let (key, chunk) = entry?;
        if key != chunk_key(id, value.len() / CHUNK)
            || chunk.is_empty()
            || chunk.len() > CHUNK
            || !value.len().is_multiple_of(CHUNK)
        {
            return Err(Error::Corrupt);
        }
        value.extend(chunk);
    }
    Ok(value)
}

#[derive(Default)]
pub(super) struct Changes {
    added: Dependencies,
    removed: Vec<TxId>,
}

impl Changes {
    pub fn stage(
        store: &crate::kv::Store,
        txn: &mut Transaction<'_>,
        delta: &Delta,
        offline: bool,
    ) -> Result<Self> {
        let mut changes = Self::default();
        let mut removed = BTreeMap::<TxId, HashSet<Edge>>::new();
        for t in &delta.removed {
            for id in t.pending_transactions() {
                let k = edge(id, t);
                if !txn.delete(&k)? {
                    return Err(Error::Corrupt);
                }
                removed.entry(id).or_default().insert(k);
            }
        }
        for t in &delta.added {
            for (id, seq) in t.pending_writes() {
                removed.remove(&id);
                txn.put(&edge(id, t), &seq.to_le_bytes())?;
                if txn.get(&chunk_key(id, 0))?.is_none() {
                    let k = prefix(Key::Pending, id);
                    let prior = txn
                        .get(&k)?
                        .as_deref()
                        .map(sequence)
                        .transpose()?
                        .unwrap_or(0);
                    if seq > prior {
                        txn.put(&k, &seq.to_le_bytes())?;
                    }
                    if offline { continue; }
                    changes
                        .added
                        .0
                        .insert(id, t.decision(id).ok_or(Error::Corrupt)?);
                }
            }
        }
        if !removed.is_empty() {
            let snapshot = store.snapshot()?;
            'writers: for (id, deleted) in removed {
                for key in snapshot.scan_keys(Range::prefix(&prefix(Key::Dependency, id)))? {
                    if !deleted.contains(key?.as_slice()) {
                        continue 'writers;
                    }
                }
                // No edge survives this manifest commit.
                if txn.delete(&prefix(Key::Pending, id))? {
                    changes.removed.push(id);
                } else {
                    for key in snapshot.scan_keys(Range::prefix(&prefix(Key::Decision, id)))? {
                        txn.erase(&key?)?;
                    }
                }
            }
        }
        Ok(changes)
    }
}
