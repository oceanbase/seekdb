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

use crate::{AlignedBuffer, ExclusiveFile, read_uninit_at, write_at};
use std::any::Any;
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub(crate) mod linux_aio;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerFault {
    delay: std::time::Duration,
    fail: bool,
}

static SKIP_WORKER_DELAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn toggle_worker_fault_delay() {
    SKIP_WORKER_DELAY.fetch_xor(true, Ordering::Relaxed);
}

impl WorkerFault {
    pub fn new(delay: std::time::Duration, fail: bool) -> Self {
        Self { delay, fail }
    }

    fn apply(&self) -> io::Result<()> {
        let mut remaining = self.delay;
        while !remaining.is_zero() && !SKIP_WORKER_DELAY.load(Ordering::Relaxed) {
            let interval = remaining.min(std::time::Duration::from_millis(10));
            thread::sleep(interval);
            remaining -= interval;
        }
        if self.fail {
            Err(io::Error::other("injected worker I/O failure"))
        } else {
            Ok(())
        }
    }
}

pub struct FileOwner(FileOwnerKind);

enum FileOwnerKind {
    Ordinary(Arc<File>),
    Exclusive(Arc<ExclusiveFile>),
}

impl From<Arc<File>> for FileOwner {
    fn from(file: Arc<File>) -> Self {
        Self(FileOwnerKind::Ordinary(file))
    }
}

impl From<Arc<ExclusiveFile>> for FileOwner {
    fn from(file: Arc<ExclusiveFile>) -> Self {
        Self(FileOwnerKind::Exclusive(file))
    }
}

impl FileOwner {
    fn as_file(&self) -> &File {
        match &self.0 {
            FileOwnerKind::Ordinary(file) => file,
            FileOwnerKind::Exclusive(file) => file.as_file(),
        }
    }
}

/// Arbitrates between the first execution and a deadline that only bounds its start.
pub struct StartDeadline {
    deadline: Instant,
    state: AtomicU8,
}

impl StartDeadline {
    const PENDING: u8 = 0;
    const STARTED: u8 = 1;
    const EXPIRED: u8 = 2;

    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            state: AtomicU8::new(Self::PENDING),
        }
    }

    pub fn expire(&self) -> bool {
        matches!(
            self.state.compare_exchange(
                Self::PENDING,
                Self::EXPIRED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ),
            Ok(_) | Err(Self::EXPIRED)
        )
    }

    pub fn has_started(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::STARTED
    }

    fn start(&self) -> io::Result<()> {
        match self.state.compare_exchange(
            Self::PENDING,
            Self::STARTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) if Instant::now() < self.deadline => Ok(()),
            Err(Self::STARTED) => Ok(()),
            _ => Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

struct OperationControl {
    cancelled: Arc<AtomicBool>,
    deadline: Option<Instant>,
    start_deadline: Option<Arc<StartDeadline>>,
}

/// Owns the entire allocation, including any prefix completed by earlier attempts.
pub struct Operation {
    file: FileOwner,
    buffer: AlignedBuffer,
    direction: Direction,
    start: usize,
    offset: u64,
    keep_alive: Option<Box<dyn Send>>,
    completion_context: Option<Box<dyn Any + Send>>,
    worker_fault: Option<WorkerFault>,
    control: Option<OperationControl>,
}

impl std::fmt::Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Operation")
            .field("direction", &self.direction)
            .field("offset", &self.offset)
            .field("remaining", &self.remaining_len())
            .finish_non_exhaustive()
    }
}

impl Operation {
    pub fn read(
        file: impl Into<FileOwner>,
        buffer: AlignedBuffer,
        offset: u64,
    ) -> io::Result<Self> {
        Self::new(file.into(), buffer, offset, Direction::Read)
    }

    pub fn write(
        file: impl Into<FileOwner>,
        buffer: AlignedBuffer,
        offset: u64,
    ) -> io::Result<Self> {
        Self::new(file.into(), buffer, offset, Direction::Write)
    }

    fn new(
        file: FileOwner,
        buffer: AlignedBuffer,
        offset: u64,
        direction: Direction,
    ) -> io::Result<Self> {
        let end = offset.checked_add(buffer.len() as u64);
        if end.is_none_or(|end| end > i64::MAX as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file range exceeds signed offsets",
            ));
        }
        Ok(Self {
            file,
            buffer,
            direction,
            start: 0,
            offset,
            keep_alive: None,
            completion_context: None,
            worker_fault: None,
            control: None,
        })
    }

    /// Moves an additional owner with the physical operation, including through backend failure.
    pub fn keep_alive<T: Send + 'static>(mut self, resource: T) -> Self {
        self.keep_alive = Some(Box::new((self.keep_alive.take(), resource)));
        self
    }

    pub fn with_completion_context<T: Send + 'static>(mut self, context: T) -> Self {
        self.completion_context = Some(Box::new(context));
        self
    }

    pub fn take_completion_context<T: Send + 'static>(&mut self) -> Option<T> {
        self.completion_context
            .take()?
            .downcast::<T>()
            .ok()
            .map(|context| *context)
    }

    pub fn has_completion_context<T: Send + 'static>(&self) -> bool {
        self.completion_context
            .as_ref()
            .is_some_and(|context| context.is::<T>())
    }

    pub fn with_control(
        mut self,
        cancelled: Arc<AtomicBool>,
        deadline: Option<Instant>,
        start_deadline: Option<Arc<StartDeadline>>,
    ) -> Self {
        self.control = Some(OperationControl {
            cancelled,
            deadline,
            start_deadline,
        });
        self
    }
    fn check_execution(&self) -> io::Result<()> {
        if let Some(control) = &self.control {
            if control.cancelled.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if let Some(deadline) = &control.start_deadline {
                return deadline.start();
            }
            if control.deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(())
    }
    pub fn with_worker_fault(mut self, fault: WorkerFault) -> Self {
        self.worker_fault = (!fault.delay.is_zero() || fault.fail).then_some(fault);
        self
    }

    /// An operation is accessible to its caller only before submission or after physical retirement.
    pub fn release_keep_alive(&mut self) {
        self.keep_alive = None;
    }

    pub fn into_buffer(self) -> AlignedBuffer {
        self.buffer
    }

    pub fn buffer(&self) -> &AlignedBuffer {
        &self.buffer
    }
    pub fn buffer_mut(&mut self) -> &mut AlignedBuffer {
        &mut self.buffer
    }
    pub fn direction(&self) -> Direction {
        self.direction
    }
    pub fn offset(&self) -> u64 {
        self.offset
    }
    pub fn remaining_len(&self) -> usize {
        self.buffer.len() - self.start
    }

    pub fn advance(mut self, count: usize) -> io::Result<Self> {
        if count > self.remaining_len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "advance exceeds remaining buffer",
            ));
        }
        self.start += count;
        self.offset += count as u64;
        Ok(self)
    }

    pub fn execute(&mut self) -> io::Result<usize> {
        self.check_execution()?;
        if let Some(fault) = self.worker_fault {
            fault.apply()?;
        }
        let count = match self.direction {
            Direction::Read => read_uninit_at(
                self.file.as_file(),
                &mut self.buffer.uninit_mut_slice()[self.start..],
                self.offset,
            ),
            Direction::Write => write_at(
                self.file.as_file(),
                &self.buffer.as_slice()[self.start..],
                self.offset,
            ),
        }?;
        if self.direction == Direction::Read {
            self.buffer.initialize_prefix(self.start + count);
        }
        Ok(count)
    }
}

/// Unique across backend instances, never reused after retirement.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SubmissionId(u64);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct SubmitFailure {
    pub operation: Operation,
    pub error: io::Error,
}

#[derive(Debug)]
pub struct Retired {
    pub operation: Operation,
    pub result: io::Result<usize>,
}

pub trait CompletionListener: Send + Sync + 'static {
    fn accepts(&self, submission: SubmissionId, operation: &Operation) -> bool;
    fn complete(&self, submission: SubmissionId, retired: Retired);
}

#[derive(Clone, Copy, Debug)]
pub enum BackendKind {
    Worker { threads: usize },
    LinuxAio,
}

#[derive(Default)]
pub struct CompletionWake {
    epoch: Mutex<u64>,
    changed: Condvar,
}
impl CompletionWake {
    pub fn epoch(&self) -> u64 {
        *self.epoch.lock().unwrap()
    }
    pub fn notify(&self) {
        let mut epoch = self.epoch.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.changed.notify_all();
    }
    pub fn wait(&self, observed: u64, timeout: Option<std::time::Duration>) {
        let epoch = self.epoch.lock().unwrap();
        if *epoch != observed {
            return;
        }
        match timeout {
            Some(timeout) => {
                drop(self.changed.wait_timeout(epoch, timeout).unwrap());
            }
            None => {
                drop(self.changed.wait(epoch).unwrap());
            }
        }
    }
}
struct Envelope {
    source: Arc<Shared>,
    id: SubmissionId,
    retired: Retired,
}
pub struct CompletionPort {
    queue: Mutex<VecDeque<Envelope>>,
    wake: Arc<CompletionWake>,
    capacity: std::sync::atomic::AtomicUsize,
}
impl CompletionPort {
    pub fn new(wake: Arc<CompletionWake>) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            wake,
            capacity: std::sync::atomic::AtomicUsize::new(0),
        }
    }
    fn reserve(&self, count: usize) -> io::Result<()> {
        let mut queue = self.queue.lock().unwrap();
        let total = self
            .capacity
            .load(Ordering::Relaxed)
            .checked_add(count)
            .ok_or_else(|| io::Error::other("completion capacity overflow"))?;
        let additional = total.saturating_sub(queue.len());
        queue.try_reserve(additional).map_err(io::Error::other)?;
        self.capacity.store(total, Ordering::Relaxed);
        Ok(())
    }
    pub fn wake(&self) -> &Arc<CompletionWake> {
        &self.wake
    }
    pub fn try_retire(&self) -> Option<(SubmissionId, Retired)> {
        let envelope = self.queue.lock().unwrap().pop_front()?;
        Some(Self::consume(envelope))
    }
    fn consume(envelope: Envelope) -> (SubmissionId, Retired) {
        envelope.source.release_admission(envelope.id);
        envelope.source.port.lock().unwrap().wake.notify();
        (envelope.id, envelope.retired)
    }
    fn discard(&self, source: &Arc<Shared>) {
        loop {
            let mut queue = self.queue.lock().unwrap();
            let Some(index) = queue
                .iter()
                .position(|event| Arc::ptr_eq(&event.source, source))
            else {
                break;
            };
            let removed = queue.remove(index);
            drop(queue);
            drop(removed);
        }
        self.wake.notify();
    }
    fn take_for(&self, source: &Arc<Shared>) -> Option<(SubmissionId, Retired)> {
        let mut queue = self.queue.lock().unwrap();
        let index = queue
            .iter()
            .position(|event| Arc::ptr_eq(&event.source, source))?;
        let envelope = queue.remove(index).unwrap();
        drop(queue);
        Some(Self::consume(envelope))
    }
}

struct State {
    accepting: bool,
    // Native retirement threads or outstanding Tokio tasks; not the OS thread count.
    workers: usize,
    failure: Option<String>,
    admitted_count: usize,
    admitted: HashSet<SubmissionId>,
    work: VecDeque<(SubmissionId, Operation)>,
    cancel: HashSet<SubmissionId>,
}

struct Shared {
    depth: usize,
    native: bool,
    discard: AtomicBool,
    state: Mutex<State>,
    work_available: Condvar,
    port: Mutex<Arc<CompletionPort>>,
    listener: OnceLock<Arc<dyn CompletionListener>>,
    #[cfg(target_os = "linux")]
    wake: Option<Arc<linux_aio::EventFd>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn wake(&self) {
        self.work_available.notify_all();
        self.port.lock().unwrap().wake.notify();
        #[cfg(target_os = "linux")]
        if let Some(wake) = &self.wake {
            wake.notify();
        }
    }

    fn release_admission(&self, id: SubmissionId) {
        let mut state = self.lock();
        state.admitted_count -= 1;
        if self.native {
            state.admitted.remove(&id);
            state.cancel.remove(&id);
        }
    }

    fn complete(
        self: &Arc<Self>,
        id: SubmissionId,
        operation: Operation,
        result: io::Result<usize>,
    ) {
        if !self.discard.load(Ordering::Acquire) {
            if let Some(listener) = self
                .listener
                .get()
                .filter(|listener| listener.accepts(id, &operation))
            {
                self.release_admission(id);
                listener.complete(id, Retired { operation, result });
                return;
            }
        }
        let port = Arc::clone(&self.port.lock().unwrap());
        port.queue.lock().unwrap().push_back(Envelope {
            source: Arc::clone(self),
            id,
            retired: Retired { operation, result },
        });
        if self.discard.load(Ordering::Acquire) {
            port.discard(self);
        } else {
            port.wake.notify();
        }
    }

    fn fail(&self, error: &io::Error) {
        let mut state = self.lock();
        state.accepting = false;
        state.failure = Some(error.to_string());
        self.work_available.notify_all();
        self.port.lock().unwrap().wake.notify();
    }
}

struct WorkerExit(Arc<Shared>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.workers -= 1;
        if thread::panicking() {
            state.accepting = false;
            state.failure = Some("I/O retirement thread panicked".into());
        }
        if state.workers == 0 || thread::panicking() {
            self.0.work_available.notify_all();
            self.0.port.lock().unwrap().wake.notify();
        }
    }
}

/// Admission remains charged until the caller consumes a retirement envelope.
/// Drop stops admission and leaves all accepted work owned by retirement threads.
pub struct Backend {
    shared: Arc<Shared>,
    joins: Vec<JoinHandle<io::Result<()>>>,
    native: bool,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Backend {
    pub fn capacity(&self) -> usize {
        self.shared.depth
    }

    pub fn is_native(&self) -> bool {
        self.native
    }

    pub fn new(kind: BackendKind, depth: usize) -> io::Result<Self> {
        if depth == 0 || depth > u32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid I/O depth",
            ));
        }
        let workers = match kind {
            BackendKind::Worker { threads } if threads != 0 && threads <= depth => threads,
            BackendKind::Worker { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "worker count must be between one and depth",
                ));
            }
            BackendKind::LinuxAio => 1,
        };
        #[cfg(not(target_os = "linux"))]
        if matches!(kind, BackendKind::LinuxAio) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        #[cfg(target_os = "linux")]
        let context = if matches!(kind, BackendKind::LinuxAio) {
            Some(linux_aio::Context::new(depth)?)
        } else {
            None
        };
        let shared = Arc::new(Shared {
            depth,
            native: matches!(kind, BackendKind::LinuxAio),
            discard: AtomicBool::new(false),
            state: Mutex::new(State {
                accepting: true,
                workers: 0,
                failure: None,
                admitted_count: 0,
                admitted: HashSet::new(),
                work: VecDeque::new(),
                cancel: HashSet::new(),
            }),
            work_available: Condvar::new(),
            port: Mutex::new(Arc::new(CompletionPort::new(Arc::new(
                CompletionWake::default(),
            )))),
            listener: OnceLock::new(),
            #[cfg(target_os = "linux")]
            wake: context.as_ref().map(|context| context.wake.clone()),
        });
        {
            let mut state = shared.lock();
            if shared.native {
                state
                    .admitted
                    .try_reserve(depth)
                    .map_err(io::Error::other)?;
            }
            state.work.try_reserve(depth).map_err(io::Error::other)?;
            state.cancel.try_reserve(depth).map_err(io::Error::other)?;
        }
        shared.port.lock().unwrap().reserve(depth)?;
        let mut backend = Self {
            shared,
            joins: Vec::new(),
            native: matches!(kind, BackendKind::LinuxAio),
            runtime: None,
        };
        #[cfg(target_os = "linux")]
        if let Some(context) = context {
            backend.spawn(move |shared| context.run(shared))?;
            return Ok(backend);
        }
        backend.runtime = Some(
            tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(workers)
                .thread_name("file-io-worker")
                .thread_keep_alive(Duration::from_secs(10))
                .build()?,
        );
        Ok(backend)
    }

    fn spawn(
        &mut self,
        run: impl FnOnce(Arc<Shared>) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        let shared = self.shared.clone();
        shared.lock().workers += 1;
        match thread::Builder::new()
            .name("file-io-aio".into())
            .spawn(move || {
                let _exit = WorkerExit(shared.clone());
                let result = run(shared.clone());
                if let Err(error) = &result {
                    shared.fail(error);
                }
                result
            }) {
            Ok(join) => {
                self.joins.push(join);
                Ok(())
            }
            Err(error) => {
                self.shared.lock().workers -= 1;
                Err(error)
            }
        }
    }

    #[allow(
        clippy::result_large_err,
        reason = "return the rejected operation and its buffer without allocating on backpressure"
    )]
    pub fn submit(&self, operation: Operation) -> Result<SubmissionId, SubmitFailure> {
        let mut state = self.shared.lock();
        let error = if self.native && operation.worker_fault.is_some() {
            Some(io::Error::new(
                io::ErrorKind::InvalidInput,
                "worker fault requires a worker backend",
            ))
        } else if !state.accepting {
            Some(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "I/O backend stopped",
            ))
        } else if state.admitted_count >= self.shared.depth {
            Some(io::Error::new(
                io::ErrorKind::WouldBlock,
                "I/O admission is full",
            ))
        } else {
            None
        };
        if let Some(error) = error {
            return Err(SubmitFailure { operation, error });
        }
        let id = match NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        {
            Ok(id) => SubmissionId(id),
            Err(_) => {
                return Err(SubmitFailure {
                    operation,
                    error: io::Error::other("I/O submission identifiers exhausted"),
                });
            }
        };
        state.admitted_count += 1;
        if self.native {
            state.admitted.insert(id);
        }
        if let Some(runtime) = &self.runtime {
            state.workers += 1;
            drop(state);
            let shared = Arc::clone(&self.shared);
            runtime.spawn_blocking(move || {
                let _exit = WorkerExit(Arc::clone(&shared));
                let mut operation = operation;
                let result = operation.execute();
                shared.complete(id, operation, result);
            });
            return Ok(id);
        }
        state.work.push_back((id, operation));
        drop(state);
        self.shared.work_available.notify_one();
        #[cfg(target_os = "linux")]
        if let Some(wake) = &self.shared.wake {
            wake.notify();
        }
        Ok(id)
    }

    /// An error is terminal and guarantees that no accepted operation still accesses its file or buffer.
    /// A failed native teardown keeps its retirement thread alive and this call waits until the deadline.
    pub fn bind_completion_port(&self, port: Arc<CompletionPort>) -> io::Result<()> {
        let state = self.shared.lock();
        if state.admitted_count != 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        port.reserve(self.capacity())?;
        *self.shared.port.lock().unwrap() = port;
        Ok(())
    }
    pub fn bind_completion_listener(
        &self,
        listener: Arc<dyn CompletionListener>,
    ) -> io::Result<()> {
        let state = self.shared.lock();
        if state.admitted_count != 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if self.shared.listener.set(listener).is_err() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        drop(state);
        Ok(())
    }
    pub fn terminal_error(&self) -> Option<io::Error> {
        let state = self.shared.lock();
        if state.workers != 0 {
            return None;
        }
        let error = state.failure.as_ref()?;
        let port = self.shared.port.lock().unwrap();
        if port
            .queue
            .lock()
            .unwrap()
            .iter()
            .any(|event| Arc::ptr_eq(&event.source, &self.shared))
        {
            return None;
        }
        Some(io::Error::other(error.clone()))
    }
    pub fn retire(&self, deadline: Instant) -> io::Result<Option<(SubmissionId, Retired)>> {
        let port = Arc::clone(&self.shared.port.lock().unwrap());
        loop {
            let epoch = port.wake.epoch();
            if let Some(event) = port.take_for(&self.shared) {
                return Ok(Some(event));
            }
            {
                let state = self.shared.lock();
                if state.workers == 0 {
                    let failure = state.failure.clone();
                    drop(state);
                    // The last task can publish after take_for above and then exit.
                    if let Some(event) = port.take_for(&self.shared) {
                        return Ok(Some(event));
                    }
                    return failure.map_or(Ok(None), |e| Err(io::Error::other(e)));
                }
            }
            let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            port.wake.wait(epoch, Some(wait));
        }
    }

    /// Requests best-effort cancellation. Success does not establish physical retirement.
    pub fn request_cancel(&self, id: SubmissionId) -> io::Result<()> {
        if !self.native {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut state = self.shared.lock();
        if !state.admitted.contains(&id) {
            return Err(io::ErrorKind::NotFound.into());
        }
        state.cancel.insert(id);
        drop(state);
        self.shared.wake();
        Ok(())
    }

    pub fn shutdown(mut self) -> io::Result<()> {
        self.stop();
        drop(self.runtime.take());
        let mut result = self
            .shared
            .lock()
            .failure
            .as_ref()
            .map_or(Ok(()), |message| Err(io::Error::other(message.clone())));
        for join in self.joins.drain(..) {
            let joined = join
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("I/O retirement thread panicked")));
            if result.is_ok() {
                result = joined;
            }
        }
        result
    }

    fn stop(&self) {
        let mut state = self.shared.lock();
        state.accepting = false;
        self.shared.discard.store(true, Ordering::Release);
        drop(state);
        let port = Arc::clone(&self.shared.port.lock().unwrap());
        port.discard(&self.shared);
        self.shared.wake();
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
        if let Some(runtime) = self.runtime.take() {
            // Drop must leave accepted operations running with their owned files and buffers.
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
fn worker(
    shared: Arc<Shared>,
    mut execute: impl FnMut(&mut Operation) -> io::Result<usize>,
) -> io::Result<()> {
    loop {
        let mut state = shared.lock();
        let (id, mut operation) = loop {
            if let Some(work) = state.work.pop_front() {
                break work;
            }
            if !state.accepting {
                return Ok(());
            }
            state = shared
                .work_available
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        };
        drop(state);
        let result = execute(&mut operation);
        shared.complete(id, operation, result);
    }
}
