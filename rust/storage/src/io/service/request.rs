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

use super::*;
use std::ops::Deref;
use std::sync::{Condvar, OnceLock};

pub(crate) trait Consumer: Send + Sync {
    fn process(&mut self, bytes: &[u8]) -> Result<i32, ()>;
}
pub(crate) type CallbackOwner = Box<dyn Consumer>;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Pending,
    Delivering(std::thread::ThreadId),
    Ready,
}
struct Progress {
    phase: Phase,
    control: Option<RequestControl>,
    lifetime: Option<RequestLifetime>,
    callback: Option<CallbackOwner>,
}
pub struct PublishedCompletion {
    pub id: RequestId,
    pub tag: u64,
    pub status: CompletionStatus,
    pub transferred: usize,
    pub depth_cost: DepthCost,
    pub physical_attempts: u64,
    buffer: Option<AlignedBuffer>,
    window: Range<usize>,
    _cell: Option<Arc<ControlCell>>,
}
impl PublishedCompletion {
    fn freeze(completion: Completion) -> Self {
        let Completion {
            id,
            tag,
            status,
            transferred,
            depth_cost,
            physical_attempts,
            operation,
            window,
            _cell,
            ..
        } = completion;
        Self {
            id,
            tag,
            status,
            transferred,
            depth_cost,
            physical_attempts,
            buffer: operation.map(Operation::into_buffer),
            window,
            _cell,
        }
    }
    pub fn data_size(&self) -> usize {
        if matches!(
            self.status,
            CompletionStatus::Cancelled | CompletionStatus::TimedOut | CompletionStatus::Shutdown
        ) {
            return 0;
        }
        self.window
            .end
            .min(self.transferred)
            .saturating_sub(self.window.start)
    }
    pub fn buffer(&self) -> Option<&[u8]> {
        self.buffer.as_ref().map(AlignedBuffer::as_slice)
    }
    pub fn data(&self) -> Option<&[u8]> {
        Some(completion_data(self.buffer()?, &self.window, self.transferred))
    }
}
struct Outcome {
    completion: PublishedCompletion,
    callback: Option<CallbackOwner>,
    callback_error: i32,
    elapsed: Duration,
}
struct Registration {
    state: Weak<RequestState>,
    deadline: Option<Instant>,
}
#[derive(Default)]
pub(super) struct Registry {
    entries: HashMap<RequestId, Registration>,
    wake_at: Option<Instant>,
}
impl Registry {
    fn insert(&mut self, state: &Arc<RequestState>) -> bool {
        let deadline = state.options.policy.deadline;
        self.entries.insert(
            state.id,
            Registration {
                state: Arc::downgrade(state),
                deadline,
            },
        );
        let earlier =
            deadline.is_some_and(|deadline| self.wake_at.is_none_or(|wake| deadline < wake));
        if earlier {
            self.wake_at = deadline;
        }
        earlier
    }
    fn remove(&mut self, id: RequestId) {
        self.entries.remove(&id);
    }
    pub(super) fn states(&self, device: Option<DeviceId>) -> Vec<Arc<RequestState>> {
        self.entries
            .values()
            .filter_map(|entry| entry.state.upgrade())
            .filter(|state| device.is_none_or(|device| state.device() == device))
            .collect()
    }
    pub(super) fn deadlines(&mut self, now: Instant) -> (Vec<Arc<RequestState>>, Option<Duration>) {
        if self.wake_at.is_none_or(|wake| wake > now) {
            return (
                Vec::new(),
                self.wake_at.map(|wake| wake.saturating_duration_since(now)),
            );
        }
        let mut expired = Vec::new();
        for entry in self.entries.values_mut() {
            if entry.deadline.is_some_and(|deadline| deadline <= now) {
                entry.deadline = None;
                if let Some(state) = entry.state.upgrade() {
                    expired.push(state);
                }
            }
        }
        self.wake_at = self
            .entries
            .values()
            .filter_map(|entry| entry.deadline)
            .min();
        (
            expired,
            self.wake_at.map(|wake| wake.saturating_duration_since(now)),
        )
    }
}
struct ResultOwner {
    outcome: OnceLock<Outcome>,
}

pub(crate) struct RequestState {
    progress: Mutex<Progress>,
    changed: Condvar,
    result: Weak<ResultOwner>,
    options: RequestOptions,
    id: RequestId,
    began: Instant,
    handles: AtomicUsize,
    submission_error: i32,
    statistics: Option<Arc<crate::io::statistics::CompletionStatistics>>,
    registry: Weak<Mutex<Registry>>,
}
/// Owns the consumer-visible lifecycle. Backend work retains the same state until retirement.
pub struct Request {
    state: Arc<RequestState>,
    result: Arc<ResultOwner>,
}
pub struct RequestResult {
    result: Arc<ResultOwner>,
}
impl Deref for RequestResult {
    type Target = PublishedCompletion;
    fn deref(&self) -> &PublishedCompletion {
        &self.result.outcome.get().unwrap().completion
    }
}
impl Clone for Request {
    fn clone(&self) -> Self {
        self.state.handles.fetch_add(1, Ordering::Relaxed);
        Self {
            state: Arc::clone(&self.state),
            result: Arc::clone(&self.result),
        }
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        if self.state.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.state.cancel(CompletionStatus::Cancelled);
            self.state.drain_delivery();
        }
    }
}
impl Request {
    pub(super) fn accepted(
        admission: &mut Admission,
        lifetime: RequestLifetime,
        callback: Option<CallbackOwner>,
        began: Instant,
    ) -> io::Result<Self> {
        let control = admission.take_control()?;
        let shared = &admission.shared;
        let result = Arc::new(ResultOwner {
            outcome: OnceLock::new(),
        });
        let request = Self {
            state: Arc::new(RequestState {
                progress: Mutex::new(Progress {
                    phase: Phase::Pending,
                    lifetime: Some(lifetime),
                    control: Some(control),
                    callback,
                }),
                changed: Condvar::new(),
                result: Arc::downgrade(&result),
                options: admission.cell.options.clone(),
                id: admission.id(),
                began,
                handles: AtomicUsize::new(1),
                submission_error: 0,
                statistics: Some(Arc::clone(&shared.statistics)),
                registry: Arc::downgrade(&shared.requests),
            }),
            result,
        };
        let earlier = shared.requests.lock().unwrap().insert(&request.state);
        if earlier {
            shared.wake.notify();
        }
        Ok(request)
    }
    pub(super) fn publisher(
        &self,
        executor: Arc<super::delivery::Executor>,
    ) -> Box<dyn RequestCompletion> {
        Box::new(Publisher {
            state: Arc::clone(&self.state),
            executor,
        })
    }
    pub fn submission_error(&self) -> i32 {
        self.state.submission_error
    }
    pub fn id(&self) -> RequestId {
        self.state.id
    }
    pub fn clone_handle(&self) -> Box<Self> {
        Box::new(self.clone())
    }
    pub fn request_cancel(&self) -> CancelOutcome {
        self.state.cancel(CompletionStatus::Cancelled)
    }
    pub fn is_finished(&self) -> bool {
        self.result.outcome.get().is_some()
    }
    pub fn elapsed_us(&self) -> i64 {
        self.result
            .outcome
            .get()
            .map_or_else(|| self.state.began.elapsed(), |o| o.elapsed)
            .as_micros()
            .min(i64::MAX as u128) as i64
    }
    pub fn data_size(&self) -> usize {
        self.result
            .outcome
            .get()
            .map_or(0, |o| o.completion.data_size())
    }
    pub fn has_callback_output(&self) -> bool {
        self.result.outcome.get().is_some_and(|o| {
            o.callback.is_some()
                && o.callback_error == 0
                && matches!(o.completion.status, CompletionStatus::Complete)
        })
    }
    pub fn data(&self) -> &[u8] {
        self.result
            .outcome
            .get()
            .and_then(|o| o.completion.data())
            .unwrap_or(&[])
    }
    /// An elapsed wait window leaves pending I/O running. Once a callback starts,
    /// this call drains it before returning so its borrowed caller context stays valid.
    pub fn wait_until(&self, until: Instant) -> io::Result<Option<RequestResult>> {
        if self.state.wait(Some(until)) {
            Ok(Some(RequestResult {
                result: Arc::clone(&self.result),
            }))
        } else {
            Ok(None)
        }
    }
    pub fn wait(&self, until: Instant) -> io::Result<RequestResult> {
        self.wait_until(until)?
            .ok_or_else(|| io::ErrorKind::WouldBlock.into())
    }
}
impl RequestState {
    pub(super) fn device(&self) -> DeviceId {
        self.options.device
    }
    pub(super) fn stop(&self) {
        self.cancel(CompletionStatus::Shutdown);
    }
    pub(super) fn expire(&self) {
        self.cancel(CompletionStatus::TimedOut);
    }
    fn published(&self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.lock().unwrap().remove(self.id);
        }
        self.changed.notify_all();
    }
    fn empty_completion(&self, status: CompletionStatus) -> Completion {
        Completion {
            id: self.id,
            tag: self.options.tag,
            status,
            transferred: 0,
            depth_cost: DepthCost {
                raw: 0,
                effective: 0,
            },
            physical_attempts: 0,
            operation: None,
            window: self.options.window.clone(),
            _cell: None,
        }
    }
    fn record_statistics(&self, outcome: &Outcome) {
        use crate::io::statistics::{CompletionEvent, CompletionOutcome};
        if let (Some(statistics), Some(lane)) = (&self.statistics, self.options.statistics_lane) {
            let success = matches!(outcome.completion.status, CompletionStatus::Complete)
                && outcome.callback_error == 0;
            let _ = statistics.record(
                lane,
                CompletionEvent {
                    outcome: if success {
                        CompletionOutcome::Success
                    } else {
                        CompletionOutcome::Failure
                    },
                    bytes: outcome.completion.data_size() as u64,
                    total_us: outcome.elapsed.as_micros().min(u64::MAX as u128) as u64,
                },
            );
        }
    }
    fn cancel(&self, status: CompletionStatus) -> CancelOutcome {
        let mut progress = self.progress.lock().unwrap();
        if progress.phase != Phase::Pending {
            return CancelOutcome::NotPending;
        }
        if matches!(status, CompletionStatus::TimedOut)
            && progress
                .control
                .as_ref()
                .and_then(|control| control.cell.start_deadline.as_ref())
                .is_some_and(|deadline| !deadline.expire())
        {
            return CancelOutcome::NotPending;
        }
        progress.phase = Phase::Delivering(std::thread::current().id());
        let callback = progress.callback.take();
        let lifetime = progress.lifetime.take();
        let cell = progress
            .control
            .as_ref()
            .map(|control| Arc::clone(&control.cell));
        drop(progress);
        if let Some(cell) = &cell {
            cell.cancel();
        }
        drop((callback, lifetime));
        let mut completion = self.empty_completion(status);
        completion._cell = cell;
        let outcome = Outcome {
            completion: PublishedCompletion::freeze(completion),
            callback: None,
            callback_error: 0,
            elapsed: self.began.elapsed(),
        };
        self.record_statistics(&outcome);
        if let Some(result) = self.result.upgrade() {
            result.outcome.set(outcome).ok().unwrap();
        } else {
            drop(outcome);
        }
        let mut progress = self.progress.lock().unwrap();
        progress.phase = Phase::Ready;
        drop(progress);
        self.published();
        CancelOutcome::Cancelled
    }
    fn drain_delivery(&self) {
        let mut progress = self.progress.lock().unwrap();
        while let Phase::Delivering(owner) = progress.phase {
            if owner == std::thread::current().id() {
                return;
            }
            progress = self.changed.wait(progress).unwrap();
        }
    }
    fn wait(&self, until: Option<Instant>) -> bool {
        let mut deadline = self.options.policy.deadline;
        let mut progress = self.progress.lock().unwrap();
        loop {
            match progress.phase {
                Phase::Ready => return true,
                // Some database consumers lend stack context to a callback. Once committed,
                // waiting must drain that callback before permitting its caller to unwind.
                Phase::Delivering(owner) => {
                    if owner == std::thread::current().id() {
                        return false;
                    }
                    progress = self.changed.wait(progress).unwrap();
                }
                Phase::Pending => {
                    let now = Instant::now();
                    if deadline.is_some_and(|d| d <= now) {
                        deadline = None;
                        drop(progress);
                        self.cancel(CompletionStatus::TimedOut);
                        progress = self.progress.lock().unwrap();
                        continue;
                    }
                    if until.is_some_and(|d| d <= now) {
                        return false;
                    }
                    let end = match (until, deadline) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    progress = match end {
                        Some(end) => {
                            self.changed
                                .wait_timeout(progress, end.saturating_duration_since(now))
                                .unwrap()
                                .0
                        }
                        None => self.changed.wait(progress).unwrap(),
                    };
                }
            }
        }
    }
    fn publish(
        &self,
        completion: Completion,
        callback_error: i32,
        callback: Option<CallbackOwner>,
        delivering: bool,
    ) {
        let mut completion = PublishedCompletion::freeze(completion);
        if callback.is_some() {
            completion.buffer = None;
            if let Some(cell) = &completion._cell {
                cell.charge.release_bytes();
            }
        }
        let mut progress = self.progress.lock().unwrap();
        let expected = if delivering {
            Phase::Delivering(std::thread::current().id())
        } else {
            Phase::Pending
        };
        if progress.phase != expected {
            let cell = completion
                .buffer
                .as_ref()
                .and(completion._cell.as_ref())
                .cloned();
            drop(progress);
            drop(completion);
            if let Some(cell) = cell {
                cell.charge.release_bytes();
            }
            return;
        }
        progress.phase = Phase::Delivering(std::thread::current().id());
        let lifetime = progress.lifetime.take();
        let callback = callback.or_else(|| progress.callback.take());
        drop(progress);
        drop(lifetime);
        let outcome = Outcome {
            completion,
            callback,
            callback_error,
            elapsed: self.began.elapsed(),
        };
        self.record_statistics(&outcome);
        if let Some(result) = self.result.upgrade() {
            result.outcome.set(outcome).ok().unwrap();
        } else {
            drop(outcome);
        }
        let mut progress = self.progress.lock().unwrap();
        progress.phase = Phase::Ready;
        drop(progress);
        self.published();
    }
}
pub(super) struct Publisher {
    pub(super) state: Arc<RequestState>,
    pub(super) executor: Arc<super::delivery::Executor>,
}
impl RequestCompletion for Publisher {
    fn complete(self: Box<Self>, completion: Completion) {
        let callback = self.state.progress.lock().unwrap().callback.is_some();
        if callback && matches!(completion.status, CompletionStatus::Complete) {
            self.executor.enqueue(Arc::clone(&self.state), completion);
        } else {
            self.state.publish(completion, 0, None, false);
        }
    }
}
pub(super) fn discard(state: Arc<RequestState>, completion: Completion) {
    state.cancel(CompletionStatus::Shutdown);
    let cell = completion._cell.clone();
    drop(completion);
    if let Some(cell) = cell {
        cell.charge.release_bytes();
    }
}
pub(super) fn deliver(state: Arc<RequestState>, completion: Completion) {
    let mut progress = state.progress.lock().unwrap();
    if progress.phase != Phase::Pending {
        let cell = completion._cell.clone();
        drop(progress);
        drop(completion);
        if let Some(cell) = cell {
            cell.charge.release_bytes();
        }
        return;
    }
    if state
        .options
        .policy
        .completion_deadline()
        .is_some_and(|until| until <= Instant::now())
    {
        drop(progress);
        state.cancel(CompletionStatus::TimedOut);
        let cell = completion._cell.clone();
        drop(completion);
        if let Some(cell) = cell {
            cell.charge.release_bytes();
        }
        return;
    }
    let Some(mut callback) = progress.callback.take() else {
        drop(progress);
        state.publish(completion, 0, None, false);
        return;
    };
    progress.phase = Phase::Delivering(std::thread::current().id());
    drop(progress);
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        callback.process(completion.data().unwrap_or(&[]))
    }))
    .ok()
    .and_then(Result::ok)
    .unwrap_or(-4000);
    state.publish(completion, error, Some(callback), true);
}
