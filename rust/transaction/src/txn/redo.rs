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

use std::sync::{atomic::Ordering, mpsc::{self, Receiver, SyncSender}};
use wal::{DurableApply, TrackedAppend, TrackedAppendBatch};

use super::{CommitPublisher, Engine, Error, Reader, Result, State, TabletId, TxId};

pub(super) enum RedoAppend {
    Queued(TrackedAppend),
    Durable(DurableApply, Vec<DurableApply>),
}

/// The WAL owns the encoded bytes. Only the mapping needed to advance the
/// transaction's checkpointable prefix travels through this bounded queue.
pub(super) struct RedoSpill {
    id: TxId,
    through: u64,
    tablets: Vec<TabletId>,
    ticket: TrackedAppendBatch,
    done: SyncSender<()>,
}

impl RedoSpill {
    pub(super) fn prepare(state: &mut State, id: TxId, tablets: Vec<TabletId>, ticket: TrackedAppendBatch) -> Self {
        let entry = state.transactions.get_mut(&id).unwrap();
        let through = entry.current_sequence();
        let writer = entry.workspace_mut().writer.get_mut().unwrap();
        let (done, completion) = mpsc::sync_channel(1);
        // The operation guard serializes submissions per transaction. The
        // single consumer completes all earlier spills before this one.
        writer.queued_parts += tablets.len() as u64;
        writer.redo_completion = Some(completion);
        Self { id, through, tablets, ticket, done }
    }

    fn apply(self, reader: &Reader) -> Result<()> {
        let (mut records, last) = self.ticket.wait().map_err(Error::Wal)?;
        records.push(last);
        {
            let mut state = reader.state.write().unwrap();
            state.running()?;
            let entry = state.transactions.get_mut(&self.id).unwrap();
            let writer = entry.workspace_mut().writer.get_mut().unwrap();
            writer.queued_parts -= records.len() as u64;
            debug_assert_eq!(self.tablets.len(), records.len());
            state.confirm_redo(self.id, self.through, self.tablets.into_iter(), &records);
        }
        let last = records.pop().unwrap();
        last.mark_applied_with(records).map_err(Error::Wal)?;
        // A later spill may already have replaced this receiver.
        let _ = self.done.send(());
        Ok(())
    }
}

impl Engine {
    pub(super) fn spill_buffered_redo(&self, id: TxId) -> Result<()> {
        let records = self.reader.state.read().unwrap().buffered_records(id);
        let ticket = self.submit_append(|wal| wal.submit_owned_batch_for_apply(records),
            |error| self.handle_append_error(error))?;
        let spill = {
            let mut state = self.reader.state.write().unwrap();
            let entry = state.transactions.get_mut(&id).unwrap();
            let buffer = entry.workspace_mut().writer.get_mut().unwrap().buffered_redo.take().unwrap();
            let redo = buffer.lock().unwrap();
            state.live.buffered_redo_bytes.fetch_sub(redo.capacity(), Ordering::Relaxed);
            let tablets = redo.iter().map(|(tablet, _)| tablet).collect();
            RedoSpill::prepare(&mut state, id, tablets, ticket)
        };
        self.queue_spill(spill)
    }

    pub(super) fn queue_spill(&self, spill: RedoSpill) -> Result<()> {
        // Backpressure must never hold the state lock needed by the consumer.
        self.spills.send(spill).map_err(|_| {
            self.fence_unpublished_effects();
            Error::Fenced
        })
    }
}

impl CommitPublisher {
    pub(super) fn apply_spills(&self, receiver: Receiver<RedoSpill>) {
        for spill in receiver {
            if spill.apply(&self.reader).is_err() {
                self.fence_pending(&mut self.pending.lock().unwrap());
                break;
            }
        }
    }
}

impl Reader {
    /// Drained before undo, abort and synchronous fragment writes. For commits
    /// the decision has already been queued and proves the prefix durable.
    pub(super) fn wait_for_redo(&self, id: TxId) -> Result<()> {
        let completion = {
            let state = self.state.read().unwrap();
            state.running()?;
            let mut writer = state.transactions[&id].workspace().writer.lock().unwrap();
            writer.redo_completion.take()
        };
        if let Some(done) = completion {
            done.recv().map_err(|_| Error::Fenced)?;
        }
        Ok(())
    }
}
