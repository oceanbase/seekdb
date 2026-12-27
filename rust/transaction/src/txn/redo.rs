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

use std::sync::mpsc::{self, Receiver, SyncSender};
use wal::{DurableApply, TrackedAppend, TrackedAppendBatch};

use super::{ActiveWriter, CommitPublisher, Engine, Error, Reader, Result, State, TabletId, TxId};

pub(super) enum RedoAppend {
    Queued(TrackedAppend),
    Durable(DurableApply, Vec<DurableApply>),
}

/// The WAL owns the encoded bytes. Only the mapping needed to advance the
/// transaction's checkpointable prefix travels through this bounded queue.
pub(super) struct RedoSpill<T = TrackedAppendBatch> {
    id: TxId,
    through: u64,
    tablets: Vec<TabletId>,
    ticket: T,
    done: SyncSender<()>,
}

impl RedoSpill {
    pub(super) fn prepare(
        writer: &mut ActiveWriter, id: TxId, through: u64, tablets: Vec<TabletId>, ticket: TrackedAppendBatch,
    ) -> Self {
        let (done, completion) = mpsc::sync_channel(1);
        // The operation guard serializes submissions per transaction. The
        // single consumer completes all earlier spills before this one.
        writer.queued_parts += tablets.len() as u64;
        writer.redo_completion = Some(completion);
        Self { id, through, tablets, ticket, done }
    }

    fn wait(self) -> Result<RedoSpill<Vec<DurableApply>>> {
        let (mut records, last) = self.ticket.wait().map_err(Error::Wal)?;
        records.push(last);
        Ok(RedoSpill { id: self.id, through: self.through, tablets: self.tablets, ticket: records, done: self.done })
    }
}

impl RedoSpill<Vec<DurableApply>> {
    fn confirm(&self, state: &mut State) {
        let entry = state.transactions.get_mut(&self.id).unwrap();
        let writer = entry.workspace_mut().writer.get_mut().unwrap();
        writer.queued_parts -= self.ticket.len() as u64;
        debug_assert_eq!(self.tablets.len(), self.ticket.len());
        state.confirm_redo(self.id, self.through, self.tablets.iter().copied(), &self.ticket);
    }

    fn finish(mut self) -> Result<()> {
        let last = self.ticket.pop().unwrap();
        last.mark_applied_with(self.ticket).map_err(Error::Wal)?;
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
            // Transfer the private tail and register its completion under
            // the same writer lock. No global transaction state changes here.
            let state = self.reader.state.read().unwrap();
            let entry = &state.transactions[&id];
            let mut writer = entry.workspace().writer.lock().unwrap();
            let buffer = writer.buffered_redo.take().unwrap();
            let redo = buffer.lock().unwrap();
            let tablets = redo.iter().map(|(tablet, _)| tablet).collect();
            RedoSpill::prepare(&mut writer, id, entry.current_sequence(), tablets, ticket)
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
        if self.drain_spills(receiver).is_err() {
            self.fence_pending(&mut self.pending.lock().unwrap());
        }
    }

    fn drain_spills(&self, receiver: Receiver<RedoSpill>) -> Result<()> {
        // Only consume the durable FIFO prefix. Never wait for a follower,
        // and bound the work that can delay other users of transaction state.
        const MAX_GROUP: usize = 32;
        let mut ready = Vec::new();
        let mut next = None;
        while let Some(first) = next.take().or_else(|| receiver.recv().ok()) {
            ready.push(first.wait()?);
            while ready.len() < MAX_GROUP {
                let Ok(spill) = receiver.try_recv() else { break };
                if !spill.ticket.is_complete() {
                    next = Some(spill);
                    break;
                }
                ready.push(spill.wait()?);
            }
            {
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                for spill in &ready {
                    spill.confirm(&mut state);
                }
            }
            for spill in ready.drain(..) {
                spill.finish()?;
            }
        }
        Ok(())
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
