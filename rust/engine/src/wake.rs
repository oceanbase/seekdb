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

//! Coalesced pressure notifications for the existing timed maintenance worker.
use crate::StorageEngine;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

pub struct MaintenanceControl {
    stopped: Arc<AtomicBool>,
    signal: mpsc::SyncSender<()>,
}

impl MaintenanceControl {
    pub(super) fn signal(&self) -> mpsc::SyncSender<()> { self.signal.clone() }
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.signal.try_send(());
    }
}

impl Drop for MaintenanceControl {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct MaintenanceWait {
    stopped: Arc<AtomicBool>,
    signal: mpsc::Receiver<()>,
}

impl MaintenanceWait {
    pub fn wait(&self, interval: Duration) -> bool {
        let _ = self.signal.recv_timeout(interval);
        !self.stopped.load(Ordering::Acquire)
    }
}

impl StorageEngine {
    /// One listener per engine lifetime. The callback runs on WAL flush,
    /// before application may have caught up. Only the worker reads the
    /// applied watermark and selects durable coverage.
    pub fn maintenance_channel(&self) -> std::io::Result<(MaintenanceControl, MaintenanceWait)> {
        let (signal, receiver) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let pressure = self.transaction_engine().resident_pressure().clone();
        let wal_step = self.wal_pressure_step();
        let start = self
            .stream
            .recovery_bounds()
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?
            .durable_end_lsn;
        let last = AtomicU64::new(start);
        let sender = signal.clone();
        self.stream
            .set_flush_callback(move |end, _| {
                let previous = last.load(Ordering::Relaxed);
                let growth = end.saturating_sub(previous);
                let step = pressure.threshold().min(1 << 20) as u64;
                if growth < wal_step && (growth < step || !pressure.is_high()) {
                    return;
                }
                if last
                    .compare_exchange(previous, end, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    let _ = sender.try_send(());
                }
            })
            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        self.maintenance.lock().map_err(|_| std::io::Error::other("storage maintenance lock poisoned"))?
            .wake = Some(signal.clone());
        Ok((
            MaintenanceControl {
                stopped: stopped.clone(),
                signal,
            },
            MaintenanceWait {
                stopped,
                signal: receiver,
            },
        ))
    }
}
