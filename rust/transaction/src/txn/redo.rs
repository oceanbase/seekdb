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

use std::sync::atomic::Ordering;
use std::{
    collections::VecDeque,
    sync::mpsc::{self, SyncSender},
};
use wal::TrackedAppendBatch;

use super::{ActiveWriter, ApplyRequest, CommitPublisher, Engine, Error, Result, Publication, TabletId, TxId};

/// The writer owns only metadata. WAL owns the bytes and delivers each
/// receipt in order. Small transactions never allocate this queue.
#[derive(Default)]
pub(super) struct PendingRedo {
    batches: VecDeque<Batch>,
}

struct Batch {
    through: u64,
    tablets: Vec<TabletId>,
    waiter: Option<SyncSender<()>>,
}

const MAX_OUTSTANDING: usize = 4;

impl ActiveWriter {
    pub(super) fn queued_parts(&self) -> u64 {
        self.pending_redo.as_ref().map_or(0, |redo| {
            redo.batches.iter().map(|batch| batch.tablets.len() as u64).sum()
        })
    }
}

impl Publication {
    pub(super) fn cancel_redo_waiters(&self) {
        for (_, entry) in self.transactions.active_entries() {
            let Some(ws) = entry.workspace.get() else { continue };
            let mut writer = ws.writer.lock().unwrap();
            if let Some(redo) = &mut writer.pending_redo {
                for batch in &mut redo.batches {
                    batch.waiter.take();
                }
            }
        }
    }
}

impl CommitPublisher {
    pub(super) fn apply_spill(&self, id: TxId, through: u64, ticket: TrackedAppendBatch) -> Result<()> {
        let (mut records, last) = ticket.wait().map_err(Error::Wal)?;
        records.push(last);
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        let writer = state
            .transactions
            .get_mut(&id)
            .ok_or(Error::Fenced)?
            .workspace_mut()
            .writer
            .get_mut()
            .unwrap();
        let batch = writer
            .pending_redo
            .as_mut()
            .and_then(|q| q.batches.pop_front())
            .ok_or(Error::Fenced)?;
        if batch.through != through || batch.tablets.len() != records.len() {
            return Err(Error::Fenced);
        }
        state.confirm_redo(id, through, batch.tablets.into_iter(), &records);
        drop(state);
        let last = records.pop().unwrap();
        last.mark_applied_with(records).map_err(Error::Wal)?;
        if let Some(waiter) = batch.waiter {
            let _ = waiter.send(());
        }
        Ok(())
    }
}

impl Engine {
    /// Register under the writer lock, then release all locks before sleeping.
    /// The operation guard excludes other producers and waiters on this writer.
    pub(super) fn wait_for_redo(&self, id: TxId) -> Result<()> {
        self.wait_for_batch(id, |batches| batches.back_mut())
    }

    fn wait_for_batch(
        &self,
        id: TxId,
        select: impl FnOnce(&mut VecDeque<Batch>) -> Option<&mut Batch>,
    ) -> Result<()> {
        let done = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let mut writer = state.transactions[&id].workspace().writer.lock().unwrap();
            let Some(redo) = &mut writer.pending_redo else {
                return Ok(());
            };
            let Some(batch) = select(&mut redo.batches) else {
                return Ok(());
            };
            let (send, recv) = mpsc::sync_channel(1);
            debug_assert!(batch.waiter.is_none());
            batch.waiter = Some(send);
            recv
        };
        done.recv().map_err(|_| Error::Fenced)
    }

    pub(super) fn spill_buffered_redo(&self, id: TxId) -> Result<()> {
        self.submit_spill(id, None)
    }

    pub(super) fn spill_row(
        &self,
        id: TxId,
        tablet: TabletId,
        through: u64,
        count: usize,
        payload: Vec<u8>,
    ) -> Result<()> {
        self.submit_spill(id, Some((tablet, through, count, payload)))
    }

    /// Only the owner may append or retract the tail. The publisher can
    /// concurrently remove an earlier head, including during a rejected append.
    fn submit_spill(&self, id: TxId, direct: Option<(TabletId, u64, usize, Vec<u8>)>) -> Result<()> {
        self.wait_for_batch(id, |batches| {
            if batches.len() < MAX_OUTSTANDING {
                None
            } else {
                batches.front_mut()
            }
        })?;
        let (through, records, buffer, staged) = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&id];
            let mut writer = entry.workspace().writer.lock().unwrap();
            let (tablets, records, buffer, staged) = if let Some((tablet, through, count, payload)) = direct {
                entry.visibility.resident_rows.fetch_add(count, Ordering::Relaxed);
                entry
                    .visibility
                    .buffered_rows
                    .fetch_add(count as u64, Ordering::Release);
                debug_assert_eq!(entry.current_sequence(), through);
                (vec![tablet], vec![payload], None, count)
            } else {
                let buffer = writer.buffered_redo.take().unwrap();
                let (tablets, records) = buffer
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(tablet, bytes)| (tablet, bytes.to_vec()))
                    .unzip();
                (tablets, records, Some(buffer), 0)
            };
            let through = entry.current_sequence();
            writer
                .pending_redo
                .get_or_insert_with(Box::default)
                .batches
                .push_back(Batch {
                    through,
                    tablets,
                    waiter: None,
                });
            (through, records, buffer, staged)
        };
        if let Err(error) = self.submit_apply(records, ApplyRequest::Redo { id, through }) {
            let state = self.reader.state.read().unwrap();
            let entry = &state.transactions[&id];
            let mut writer = entry.workspace().writer.lock().unwrap();
            let tail = writer.pending_redo.as_mut().unwrap().batches.pop_back().unwrap();
            debug_assert_eq!(through, tail.through);
            writer.buffered_redo = buffer;
            entry
                .visibility
                .resident_rows
                .fetch_sub(staged, Ordering::Relaxed);
            entry
                .visibility
                .buffered_rows
                .fetch_sub(staged as u64, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }
}
