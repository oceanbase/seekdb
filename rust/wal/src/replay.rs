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

use crate::format::{copied_bytes, Error};
use crate::{Cursor, Next, Stream};
use std::array;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

pub const LANES: usize = 32;
const MAX_SCN: u64 = (1 << 62) - 1;
const PRE_BARRIER: u32 = 1 << 30;
const POST_BARRIER: u32 = 1 << 31;
const PADDING_TYPE: i16 = 25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub lsn: u64,
    pub scn: u64,
}

pub struct Policy {
    pub max_pending_bytes: usize,
    pub max_pending_records: usize,
    pub memory_budget: usize,
    pub budget_refresh_interval: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Retry(i32),
    Fatal(i32),
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Wal(Error),
    Header,
    Order,
    Oversized,
    Redo(i32),
    Abandoned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub position: Position,
    pub kind: FailureKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub next_unapplied: Position,
    pub next_unsubmitted: Position,
    pub pending_records: usize,
    pub pending_bytes: usize,
    pub failure: Option<Failure>,
}

impl Snapshot {
    pub fn max_applied_scn(self) -> u64 {
        self.next_unapplied.scn.saturating_sub(1)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum WaitError {
    Timeout,
    Stopped,
    Failed(Failure),
}

pub enum Claim {
    Work(Task),
    RefreshBudget,
    Done,
}

/// Holds a claim until the handler has returned and its outcome can be reported.
pub struct Task {
    replay: Arc<Inner>,
    position: Position,
    log_type: i16,
    lane: usize,
    payload: Option<Arc<Vec<u8>>>,
}

impl Task {
    pub fn position(&self) -> Position {
        self.position
    }

    pub fn log_type(&self) -> i16 {
        self.log_type
    }

    pub fn lane(&self) -> usize {
        self.lane
    }

    pub fn payload(&self) -> &[u8] {
        self.payload.as_deref().expect("live replay task")
    }

    pub fn report(mut self, outcome: Outcome) {
        drop(self.payload.take());
        self.replay.report(self.position, Ok(outcome));
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if let Some(payload) = self.payload.take() {
            drop(payload);
            self.replay
                .report(self.position, Err(FailureKind::Abandoned));
        }
    }
}

pub struct Replay {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    wake: Arc<Wake>,
    stream: Stream,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Epoch {
    changes: u64,
    wal: u64,
}

#[derive(Default)]
pub(crate) struct Wake {
    epoch: Mutex<Epoch>,
    changed: Condvar,
}

impl Wake {
    fn epoch(&self) -> Epoch {
        *self.epoch.lock().unwrap()
    }

    pub(crate) fn notify_wal(&self) {
        self.notify(true);
    }

    fn notify(&self, wal: bool) {
        let mut epoch = self.epoch.lock().unwrap();
        epoch.changes = epoch.changes.wrapping_add(1);
        if wal {
            epoch.wal = epoch.wal.wrapping_add(1);
        }
        self.changed.notify_all();
    }

    fn wait(&self, epoch: Epoch, deadline: Option<Instant>) {
        let current = self.epoch.lock().unwrap();
        if current.changes == epoch.changes {
            if let Some(deadline) = deadline {
                drop(
                    self.changed
                        .wait_timeout(current, deadline.saturating_duration_since(Instant::now()))
                        .unwrap(),
                );
            } else {
                drop(self.changed.wait(current).unwrap());
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Header {
    log_type: i16,
    lane: usize,
    pre: bool,
    post: bool,
}

impl Header {
    // ObLogBaseHeader uses fixed-width, big-endian serialization.
    fn decode(payload: &[u8]) -> Option<Self> {
        let (version, rest) = payload.split_first_chunk::<2>()?;
        let (log_type, rest) = rest.split_first_chunk::<2>()?;
        let (flags, rest) = rest.split_first_chunk::<4>()?;
        let (hint, _) = rest.split_first_chunk::<8>()?;
        let log_type = i16::from_be_bytes(*log_type);
        if u16::from_be_bytes(*version) != 1 || log_type <= 0 {
            return None;
        }
        let flags = u32::from_be_bytes(*flags);
        Some(Self {
            log_type,
            lane: (u64::from_be_bytes(*hint) as usize) & (LANES - 1),
            pre: flags & PRE_BARRIER != 0,
            post: flags & POST_BARRIER != 0,
        })
    }
}

enum RecordState {
    Ready,
    Executing,
    Cancelled,
    Retry { at: Instant },
}

struct Record {
    header: Header,
    payload: Option<Arc<Vec<u8>>>,
    scn: u64,
    attempts: u32,
    state: RecordState,
}

enum ReadState {
    Advance,
    Staged(Option<Instant>),
    End(u64),
    Limited,
    Retry(Instant),
}

struct Reader {
    cursor: Cursor,
    state: ReadState,
}

#[derive(PartialEq, Eq)]
enum Mode {
    Running,
    Sealed,
    Stopped,
}

struct State {
    reader: Option<Reader>,
    checkpoint_scn: u64,
    upper_scn: u64,
    frontier: Position,
    records: BTreeMap<u64, Record>,
    lanes: [VecDeque<u64>; LANES],
    next_lane: usize,
    post: Option<u64>,
    pending_bytes: usize,
    policy: Policy,
    refresh_budget_at: Instant,
    paused: bool,
    mode: Mode,
    failure: Option<Failure>,
}

impl Replay {
    /// The checkpoint SCN is inclusive. The supplied LSN may point to a WAL prefix
    /// older than the checkpoint.
    pub fn new(
        stream: &Stream,
        checkpoint: Position,
        upper_scn: u64,
        policy: Policy,
    ) -> Result<Self, Error> {
        if checkpoint.scn > MAX_SCN
            || upper_scn > MAX_SCN
            || policy.max_pending_bytes == 0
            || policy.max_pending_records == 0
        {
            return Err(Error::Invalid);
        }
        let wal = stream.progress()?;
        if checkpoint.lsn < wal.base_lsn {
            return Err(Error::OutLower);
        }
        if checkpoint.lsn > wal.end_lsn {
            return Err(Error::OutUpper);
        }
        let wake = Arc::new(Wake::default());
        stream.watch_replay(&wake)?;
        Ok(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    reader: Some(Reader {
                        cursor: stream.cursor(checkpoint.lsn, false),
                        state: ReadState::Advance,
                    }),
                    checkpoint_scn: checkpoint.scn,
                    upper_scn,
                    frontier: checkpoint,
                    records: BTreeMap::new(),
                    lanes: array::from_fn(|_| VecDeque::new()),
                    next_lane: 0,
                    post: None,
                    pending_bytes: 0,
                    policy,
                    refresh_budget_at: Instant::now(),
                    paused: false,
                    mode: Mode::Running,
                    failure: None,
                }),
                wake,
                stream: stream.clone(),
            }),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner.state.lock().unwrap().snapshot()
    }

    pub fn set_paused(&self, paused: bool) {
        self.inner.state.lock().unwrap().paused = paused;
        self.inner.wake.notify(false);
    }

    pub fn raise_limit(&self, upper_scn: u64) -> Result<(), Error> {
        if upper_scn > MAX_SCN {
            return Err(Error::Invalid);
        }
        let mut state = self.inner.state.lock().unwrap();
        if upper_scn > state.upper_scn {
            state.upper_scn = upper_scn;
            if let Some(reader) = &mut state.reader {
                if matches!(reader.state, ReadState::Limited) {
                    reader.state = ReadState::Advance;
                }
            }
        }
        drop(state);
        self.inner.wake.notify(false);
        Ok(())
    }

    pub fn set_memory_budget(&self, bytes: usize) {
        self.inner.state.lock().unwrap().policy.memory_budget = bytes;
        self.inner.wake.notify(false);
    }

    /// Stop admission and claims. Issued tasks keep their payload until reported.
    pub fn stop(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.mode = Mode::Stopped;
        state.release_queued();
        drop(state);
        self.inner.stream.unwatch_replay(&self.inner.wake);
        self.inner.wake.notify(false);
    }

    pub fn wait_through(&self, target_lsn: u64, deadline: Instant) -> Result<Snapshot, WaitError> {
        loop {
            let epoch = self.inner.wake.epoch();
            let state = self.inner.state.lock().unwrap();
            let snapshot = state.snapshot();
            if let Some(failure) = snapshot.failure {
                return Err(WaitError::Failed(failure));
            }
            if state.mode == Mode::Stopped {
                return Err(WaitError::Stopped);
            }
            if snapshot.next_unapplied.lsn >= target_lsn {
                return Ok(snapshot);
            }
            if state.mode == Mode::Sealed {
                return Err(WaitError::Stopped);
            }
            if Instant::now() >= deadline {
                return Err(WaitError::Timeout);
            }
            drop(state);
            self.inner.wake.wait(epoch, Some(deadline));
        }
    }

    /// Freeze a recovered stream before transferring its watermark to apply.
    /// Redo leases still in flight are released only when their workers report.
    pub fn seal_through(&self, target_lsn: u64) -> Result<Snapshot, WaitError> {
        let mut state = self.inner.state.lock().unwrap();
        let snapshot = state.snapshot();
        if let Some(failure) = snapshot.failure {
            return Err(WaitError::Failed(failure));
        }
        if state.mode == Mode::Stopped {
            return Err(WaitError::Stopped);
        }
        if snapshot.next_unapplied.lsn < target_lsn {
            return Err(WaitError::Timeout);
        }
        state.mode = Mode::Sealed;
        state.release_queued();
        drop(state);
        self.inner.stream.unwatch_replay(&self.inner.wake);
        self.inner.wake.notify(false);
        Ok(snapshot)
    }

    /// Workers execute outside the scheduler lock. A waiting worker can also
    /// read WAL when nothing can be claimed and the admission window has room.
    pub fn claim(&self) -> Claim {
        loop {
            let epoch = self.inner.wake.epoch();
            let mut state = self.inner.state.lock().unwrap();
            if state.mode != Mode::Running || state.failure.is_some() {
                return Claim::Done;
            }
            let now = Instant::now();
            let mut deadline = None;
            if let Some(task) = state.claim_ready(&self.inner, now, &mut deadline) {
                return Claim::Work(task);
            }
            if !state.paused
                && state.post.is_none()
                && state.records.len() < state.policy.max_pending_records
            {
                if let Some(mut reader) = state.reader.take() {
                    if state.can_advance(&reader, epoch, now, &mut deadline) {
                        if matches!(reader.state, ReadState::Staged(_)) {
                            if let Some(interval) = state.policy.budget_refresh_interval {
                                if now >= state.refresh_budget_at {
                                    state.refresh_budget_at = now + interval;
                                    state.reader = Some(reader);
                                    return Claim::RefreshBudget;
                                }
                            }
                            if state.admit(&mut reader, now) {
                                if state.failure.is_none() {
                                    state.reader = Some(reader);
                                }
                                drop(state);
                                self.inner.wake.notify(false);
                                continue;
                            }
                            if let ReadState::Staged(Some(at)) = reader.state {
                                earlier(&mut deadline, at);
                            }
                            if state.policy.budget_refresh_interval.is_some() {
                                earlier(&mut deadline, state.refresh_budget_at);
                            }
                        } else {
                            let upper = state.upper_scn;
                            drop(state);
                            let result = reader.cursor.next(upper);
                            let wal_failure = if matches!(result, Err(Error::Io | Error::NoMemory))
                            {
                                self.inner.stream.status().err()
                            } else {
                                None
                            };
                            let mut state = self.inner.state.lock().unwrap();
                            if state.mode == Mode::Running && state.failure.is_none() {
                                if let Some(error) = wal_failure {
                                    let position = state.frontier;
                                    state.fail(position, FailureKind::Wal(error));
                                } else {
                                    state.read_result(&mut reader, result, upper, epoch.wal);
                                    if state.failure.is_none() {
                                        state.reader = Some(reader);
                                    }
                                }
                            }
                            drop(state);
                            self.inner.wake.notify(false);
                            continue;
                        }
                    }
                    state.reader = Some(reader);
                }
            }
            drop(state);
            self.inner.wake.wait(epoch, deadline);
        }
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.stop();
    }
}

fn earlier(deadline: &mut Option<Instant>, at: Instant) {
    *deadline = Some(deadline.map_or(at, |existing| existing.min(at)));
}

fn backoff(attempts: u32) -> Duration {
    Duration::from_micros(50 << attempts.min(10))
}

impl State {
    fn snapshot(&self) -> Snapshot {
        let next_unapplied =
            self.records
                .first_key_value()
                .map_or(self.frontier, |(&lsn, record)| Position {
                    lsn,
                    scn: record.scn,
                });
        Snapshot {
            next_unapplied,
            next_unsubmitted: self.frontier,
            pending_records: self.records.len(),
            pending_bytes: self.pending_bytes,
            failure: self.failure,
        }
    }

    fn can_advance(
        &self,
        reader: &Reader,
        epoch: Epoch,
        now: Instant,
        deadline: &mut Option<Instant>,
    ) -> bool {
        match reader.state {
            ReadState::Advance | ReadState::Staged(None) => true,
            ReadState::End(seen) => seen != epoch.wal,
            ReadState::Limited => false,
            ReadState::Retry(at) | ReadState::Staged(Some(at)) => {
                if now < at {
                    earlier(deadline, at);
                }
                now >= at
            }
        }
    }

    fn read_result(
        &mut self,
        reader: &mut Reader,
        result: crate::format::Result<Next>,
        upper: u64,
        wal_epoch: u64,
    ) {
        reader.state = match result {
            Ok(Next::Entry) => ReadState::Staged(None),
            Ok(Next::End) => {
                self.frontier.lsn = self.frontier.lsn.max(reader.cursor.next_lsn());
                ReadState::End(wal_epoch)
            }
            Ok(Next::BlockedByReplayablePoint) => {
                self.frontier.scn = self.frontier.scn.max(reader.cursor.next_min_scn());
                if upper == self.upper_scn {
                    ReadState::Limited
                } else {
                    ReadState::Advance
                }
            }
            Err(Error::Io | Error::NoMemory) => {
                ReadState::Retry(Instant::now() + Duration::from_millis(10))
            }
            Err(error) => {
                self.fail(self.frontier, FailureKind::Wal(error));
                ReadState::Limited
            }
        };
    }

    // Returns true when admission or a terminal transition changed readiness.
    fn admit(&mut self, reader: &mut Reader, now: Instant) -> bool {
        reader.state = ReadState::Staged(None);
        let cursor = &reader.cursor;
        let position = Position {
            lsn: cursor.lsn(),
            scn: cursor.scn(),
        };
        if position.scn < self.checkpoint_scn {
            self.frontier.lsn = cursor.end_lsn();
        } else {
            if position.lsn < self.frontier.lsn
                || position.scn < self.frontier.scn
                || position.scn >= MAX_SCN
            {
                self.fail(position, FailureKind::Order);
                return true;
            }
            let Some(header) = Header::decode(cursor.payload()) else {
                self.fail(position, FailureKind::Header);
                return true;
            };
            if header.log_type != PADDING_TYPE {
                let bytes = cursor.payload_len();
                if bytes > self.policy.max_pending_bytes {
                    self.fail(position, FailureKind::Oversized);
                    return true;
                }
                // Once admitted, a task can always execute. Soft headroom can
                // shrink below one legal record, so allow one when nonzero.
                let available = self.policy.max_pending_bytes - self.pending_bytes;
                if bytes > available || self.pending_bytes >= self.policy.memory_budget {
                    return false;
                }
                let Ok(payload) = copied_bytes(cursor.payload()) else {
                    // Keep the cursor at this entry and wait before allocating again.
                    reader.state = ReadState::Staged(Some(now + Duration::from_millis(10)));
                    return false;
                };
                self.records.insert(
                    position.lsn,
                    Record {
                        header,
                        payload: Some(Arc::new(payload)),
                        scn: position.scn,
                        attempts: 0,
                        state: RecordState::Ready,
                    },
                );
                self.lanes[header.lane].push_back(position.lsn);
                self.pending_bytes += bytes;
                if header.post {
                    self.post = Some(position.lsn);
                }
            }
            self.frontier = Position {
                lsn: cursor.end_lsn(),
                scn: position.scn + 1,
            };
        }
        reader.state = ReadState::Advance;
        true
    }

    fn claim_ready(
        &mut self,
        inner: &Arc<Inner>,
        now: Instant,
        deadline: &mut Option<Instant>,
    ) -> Option<Task> {
        let (&first, _) = self.records.first_key_value()?;
        for offset in 0..LANES {
            let lane = (self.next_lane + offset) % LANES;
            let Some(&lsn) = self.lanes[lane].front() else {
                continue;
            };
            let record = self.records.get_mut(&lsn).unwrap();
            if record.header.pre && first != lsn {
                continue;
            }
            match record.state {
                RecordState::Executing | RecordState::Cancelled => continue,
                RecordState::Retry { at, .. } if at > now => {
                    earlier(deadline, at);
                    continue;
                }
                _ => {}
            }
            record.state = RecordState::Executing;
            self.next_lane = (lane + 1) % LANES;
            return Some(Task {
                replay: Arc::clone(inner),
                position: Position {
                    lsn,
                    scn: record.scn,
                },
                log_type: record.header.log_type,
                lane,
                payload: record.payload.clone(),
            });
        }
        None
    }

    fn fail(&mut self, position: Position, kind: FailureKind) {
        if self.failure.is_none() {
            log::error!(
                "WAL replay failed at LSN {} SCN {}: {:?}",
                position.lsn,
                position.scn,
                kind
            );
            self.failure = Some(Failure { position, kind });
            self.release_queued();
        }
    }

    fn release_queued(&mut self) {
        self.reader = None;
        // Keep positions for progress queries during teardown. The in-flight
        // handlers still need their buffers until they report.
        for record in self.records.values_mut() {
            if !matches!(record.state, RecordState::Executing) {
                self.pending_bytes -= record.release();
            }
        }
    }
}

impl Record {
    fn release(&mut self) -> usize {
        self.state = RecordState::Cancelled;
        self.payload.take().map_or(0, |bytes| bytes.len())
    }
}

impl Inner {
    fn report(&self, position: Position, outcome: Result<Outcome, FailureKind>) {
        let mut state = self.state.lock().unwrap();
        let terminal = state.mode != Mode::Running || state.failure.is_some();
        let record = state
            .records
            .get_mut(&position.lsn)
            .expect("issued replay task");
        if terminal {
            let bytes = record.release();
            state.pending_bytes -= bytes;
            if state.mode == Mode::Sealed {
                match outcome {
                    Ok(Outcome::Fatal(code)) => state.fail(position, FailureKind::Redo(code)),
                    Err(kind) => state.fail(position, kind),
                    _ => {}
                }
            }
        } else {
            match outcome {
                Ok(Outcome::Applied) => {
                    let lane = record.header.lane;
                    let bytes = record.release();
                    state.records.remove(&position.lsn);
                    state.lanes[lane].pop_front();
                    state.pending_bytes -= bytes;
                    if state.post == Some(position.lsn) {
                        state.post = None;
                    }
                }
                Ok(Outcome::Retry(code)) => {
                    record.state = RecordState::Retry {
                        at: Instant::now() + backoff(record.attempts),
                    };
                    if record.attempts == 0 || (record.attempts + 1) % 256 == 0 {
                        log::warn!(
                            "WAL redo retry at LSN {} SCN {}: code {}, attempt {}",
                            position.lsn,
                            position.scn,
                            code,
                            record.attempts + 1
                        );
                    }
                    record.attempts = record.attempts.saturating_add(1);
                }
                Ok(Outcome::Fatal(code)) => {
                    record.state = RecordState::Cancelled;
                    state.fail(position, FailureKind::Redo(code));
                }
                Ok(Outcome::Stopped) => {
                    record.state = RecordState::Cancelled;
                    state.mode = Mode::Stopped;
                    state.release_queued();
                }
                Err(kind) => {
                    record.state = RecordState::Cancelled;
                    state.fail(position, kind);
                }
            }
        }
        drop(state);
        self.wake.notify(false);
    }
}
