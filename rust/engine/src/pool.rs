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

//! The scheduler owns admission and the busy tablet set. A slot has at most
//! one job, including its uncollected completion. No queue of pinned roots.
use crate::{worker::supervised, Error, StorageEngine};
use std::io;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use crate::tablet::HistoryPlan;
use transaction::TabletId;

const KEEP_ALIVE: Duration = Duration::from_secs(30);
pub(super) const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) enum Job {
    Flush(Arc<[TabletId]>),
    Merge(Vec<HistoryPlan>),
}

impl Job {
    pub fn run(self, engine: &StorageEngine) -> Result<(), Error> {
        let tablets = engine.tablets();
        let tx = engine.transaction_engine();
        match self {
            Self::Flush(ids) => tablets.flush_checkpoint_tablets(tx, &ids, Some(FLUSH_TIMEOUT)),
            Self::Merge(plans) => plans
                .into_iter()
                .try_for_each(|plan| tablets.execute_history(tx, plan).map(|_| ())),
        }
        .map_err(Error::Tablet)
    }
}

enum Activity {
    Flush(Arc<[TabletId]>),
    Merge(Vec<TabletId>),
    Idle(Instant),
}

struct Slot {
    send: mpsc::SyncSender<Job>,
    done: mpsc::Receiver<bool>,
    handle: JoinHandle<()>,
    activity: Activity,
}

impl Slot {
    fn start(
        engine: Arc<StorageEngine>,
        wake: mpsc::SyncSender<()>,
        name: &'static str,
    ) -> io::Result<Self> {
        let (send, jobs) = mpsc::sync_channel::<Job>(1);
        let (reply, done) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name(format!("{name}-io"))
            .spawn(move || {
                supervised(name, || {
                    for job in jobs {
                        let retry = match job.run(&engine) {
                            Ok(()) => false,
                            Err(error) if error.retry_maintenance() => true,
                            Err(error) => return Err(error),
                        };
                        // Publish completion before waking. A coalesced wake is enough.
                        let _ = reply.send(retry);
                        let _ = wake.try_send(());
                    }
                    Ok(())
                })
            })?;
        Ok(Self {
            send,
            done,
            handle,
            activity: Activity::Idle(Instant::now()),
        })
    }

    fn stop(self) {
        drop(self.send);
        let _ = self.handle.join();
    }
}

pub(super) struct Pool {
    engine: Arc<StorageEngine>,
    name: &'static str,
    wake: mpsc::SyncSender<()>,
    slots: Vec<Slot>,
    limit: usize,
}

#[derive(Default)]
pub(super) struct Completed {
    pub flushed: bool,
    pub retry_flush: bool,
}

impl Pool {
    pub fn new(engine: Arc<StorageEngine>, name: &'static str, wake: mpsc::SyncSender<()>) -> Self {
        Self {
            engine,
            name,
            wake,
            slots: Vec::new(),
            limit: 1,
        }
    }

    pub fn available(&self) -> usize {
        self.limit.saturating_sub(
            self.slots
                .iter()
                .filter(|s| !matches!(s.activity, Activity::Idle(_)))
                .count(),
        )
    }

    pub fn active_flushes(&self) -> bool {
        self.slots.iter().any(|s| matches!(s.activity, Activity::Flush(_)))
    }

    pub fn flushing(&self, tablet: TabletId) -> bool {
        self.slots.iter().any(|s| matches!(&s.activity, Activity::Flush(ids) if ids.contains(&tablet)))
    }

    pub fn merging(&self, tablet: TabletId) -> bool {
        self.slots.iter().any(|s| matches!(&s.activity, Activity::Merge(ids) if ids.contains(&tablet)))
    }

    pub fn active_merges(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| matches!(slot.activity, Activity::Merge(_)))
            .count()
    }

    // Leave capacity for the next flush even during long compactions.
    pub fn merge_slots(&self, pressured: bool) -> usize {
        // Let one history job make progress under pressure without queuing
        // more pinned views or occupying the other flush workers.
        let cap = if pressured { 1 } else { (self.limit - self.limit.div_ceil(4)).max(1) };
        self.available()
            .min(cap.saturating_sub(self.active_merges()))
    }

    pub fn submit(&mut self, job: Job) -> io::Result<()> {
        debug_assert!(self.available() > 0);
        let slot = match self
            .slots
            .iter_mut()
            .find(|s| matches!(s.activity, Activity::Idle(_)))
        {
            Some(slot) => slot,
            None => {
                self.slots.push(Slot::start(
                    self.engine.clone(),
                    self.wake.clone(),
                    self.name,
                )?);
                self.slots.last_mut().unwrap()
            }
        };
        slot.activity = match &job {
            Job::Flush(ids) => Activity::Flush(ids.clone()),
            Job::Merge(plans) => Activity::Merge(plans.iter().map(HistoryPlan::tablet).collect()),
        };
        slot.send
            .send(job)
            .map_err(|_| io::Error::other("maintenance worker stopped"))
    }

    pub fn idle_timeout(&self, interval: Duration) -> Duration {
        self.slots
            .iter()
            .fold(interval, |wait, slot| match slot.activity {
                Activity::Idle(since) => wait.min(KEEP_ALIVE.saturating_sub(since.elapsed())),
                _ => wait,
            })
    }

    pub fn collect(&mut self, limit: usize) -> io::Result<Completed> {
        self.limit = limit.max(1);
        let mut completed = Completed::default();
        for slot in &mut self.slots {
            if matches!(slot.activity, Activity::Idle(_)) {
                continue;
            }
            let retry = match slot.done.try_recv() {
                Ok(retry) => retry,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(_) => return Err(io::Error::other("lost maintenance worker")),
            };
            if matches!(slot.activity, Activity::Flush(_)) {
                completed.flushed = true;
                completed.retry_flush |= retry;
            }
            slot.activity = Activity::Idle(Instant::now());
        }
        for i in (0..self.slots.len()).rev() {
            if let Activity::Idle(since) = self.slots[i].activity {
                if self.slots.len() > self.limit || since.elapsed() >= KEEP_ALIVE {
                    self.slots.swap_remove(i).stop();
                }
            }
        }
        Ok(completed)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for slot in self.slots.drain(..) {
            slot.stop();
        }
    }
}
