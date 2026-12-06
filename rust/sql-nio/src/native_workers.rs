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
//! Fixed Rust workers own native SQL sessions and their transaction handles.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use sql_binding::native_client::{IdleConnection, NativeConnection};

use crate::bridge::ffi::{NativeCommandAction, NativeStackBounds, ResponseStatus};
use crate::native_dispatch::{dispatch_native_command, reject_busy};
use crate::{
    begin_worker_request, mark_connection_error, nio_commit_request, nio_prepare_commit,
    nio_response_flush, request_close, Conn, DecodedPacket, NioConnectionHandle,
    NIO_AUTH_NO_CHANGE,
};

const WORKER_STACK: usize = 4 * 1024 * 1024;
const DEFAULT_QUEUE_DEPTH: usize = 64;
const MAX_QUEUE_DEPTH: usize = 1024;
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
const MAX_WORKERS: usize = 64;

pub(crate) struct NativeWorkers {
    workers: Vec<(Arc<WorkerQueue>, JoinHandle<()>)>,
}

pub(crate) struct SessionSlot {
    id: u32,
    seed: Mutex<Option<IdleConnection>>,
    closed: AtomicBool,
}

impl SessionSlot {
    pub(crate) fn new(seed: IdleConnection) -> Self {
        Self {
            id: seed.connection_id(),
            seed: Mutex::new(Some(seed)),
            closed: AtomicBool::new(false),
        }
    }
}

struct Job {
    conn: Arc<Conn>,
    session: Arc<SessionSlot>,
    generation: u64,
    body: Vec<u8>,
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    queued_bytes: usize,
    cleanup: bool,
    stopped: bool,
}

pub(crate) struct WorkerQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    capacity: usize,
}

impl NativeWorkers {
    pub(crate) fn start() -> io::Result<Self> {
        let default_workers =
            thread::available_parallelism().map_or(1, |available| available.get().min(4));
        let count = setting("SEEKDB_SQL_WORKERS", default_workers, MAX_WORKERS)?;
        let capacity = setting(
            "SEEKDB_SQL_QUEUE_DEPTH",
            DEFAULT_QUEUE_DEPTH,
            MAX_QUEUE_DEPTH,
        )?;
        let mut group = Self {
            workers: Vec::with_capacity(count),
        };
        for index in 0..count {
            let queue = Arc::new(WorkerQueue {
                state: Mutex::new(QueueState::default()),
                ready: Condvar::new(),
                capacity,
            });
            let worker = Arc::clone(&queue);
            let (started, check) = std::sync::mpsc::sync_channel(1);
            let join = thread::Builder::new()
                .name(format!("sql-worker-{index}"))
                .stack_size(WORKER_STACK)
                .spawn(move || {
                    let stack = match stack_bounds() {
                        Ok(stack) => stack,
                        Err(error) => {
                            let _ = started.send(Err(error));
                            return;
                        }
                    };
                    if started.send(Ok(())).is_ok() {
                        let outcome = std::panic::catch_unwind(move || worker.run(stack));
                        if outcome.is_err() {
                            std::process::abort();
                        }
                    }
                })?;
            group.workers.push((queue, join));
            check
                .recv()
                .map_err(|_| io::Error::other("SQL worker exited while starting"))??;
        }
        Ok(group)
    }

    pub(crate) fn queues(&self) -> Vec<Arc<WorkerQueue>> {
        self.workers
            .iter()
            .map(|(queue, _)| Arc::clone(queue))
            .collect()
    }
}

impl Drop for NativeWorkers {
    fn drop(&mut self) {
        for (queue, _) in &self.workers {
            queue.state.lock().unwrap().stopped = true;
            queue.ready.notify_one();
        }
        for (_, join) in self.workers.drain(..) {
            let _ = join.join();
        }
    }
}

fn setting(name: &str, default: usize, max: usize) -> io::Result<usize> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name} must be in 1..={max}"),
                )
            }),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

fn stack_bounds() -> io::Result<NativeStackBounds> {
    // Only the current thread initializes and destroys this platform attribute.
    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    let mut base = std::ptr::null_mut();
    let mut size = 0;
    let (code, destroyed) = unsafe {
        let initial = libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr());
        if initial != 0 {
            return Err(io::Error::from_raw_os_error(initial));
        }
        let code = libc::pthread_attr_getstack(attr.as_ptr(), &mut base, &mut size);
        (code, libc::pthread_attr_destroy(attr.as_mut_ptr()))
    };
    for result in [code, destroyed] {
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
    }
    let low = base as usize;
    let high = low
        .checked_add(size)
        .filter(|&high| high > low)
        .ok_or_else(|| io::Error::other("invalid SQL worker stack"))?;
    Ok(NativeStackBounds { low, high })
}

impl WorkerQueue {
    fn submit(&self, job: Job) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.stopped || state.jobs.len() >= self.capacity {
            return false;
        }
        let Some(queued_bytes) = state
            .queued_bytes
            .checked_add(job.body.len())
            .filter(|&bytes| bytes <= MAX_QUEUED_BYTES)
        else {
            return false;
        };
        state.queued_bytes = queued_bytes;
        state.jobs.push_back(job);
        self.ready.notify_one();
        true
    }

    fn run(&self, stack: NativeStackBounds) {
        let mut sessions = HashMap::<u32, (Arc<SessionSlot>, NativeConnection)>::new();
        loop {
            let (job, cleanup) = {
                let mut state = self.state.lock().unwrap();
                while !state.stopped && state.jobs.is_empty() && !state.cleanup {
                    state = self.ready.wait(state).unwrap();
                }
                if state.stopped {
                    let waiting = std::mem::take(&mut state.jobs);
                    state.queued_bytes = 0;
                    drop(state);
                    for job in waiting {
                        let handle = NioConnectionHandle { conn: job.conn };
                        complete(&handle, job.generation, NativeCommandAction::Close);
                    }
                    break;
                }
                let job = state.jobs.pop_front();
                if let Some(job) = &job {
                    state.queued_bytes -= job.body.len();
                }
                (job, std::mem::take(&mut state.cleanup))
            };
            if cleanup {
                sessions.retain(|_, (session, connection)| {
                    if session.closed.load(Ordering::Acquire) {
                        let _ = connection.native_disconnect();
                        false
                    } else {
                        true
                    }
                });
            }
            if let Some(job) = job {
                process(job, &stack, &mut sessions);
            }
        }
        for (_, (_, mut connection)) in sessions {
            let _ = connection.native_disconnect();
        }
    }
}

fn process(
    job: Job,
    stack: &NativeStackBounds,
    sessions: &mut HashMap<u32, (Arc<SessionSlot>, NativeConnection)>,
) {
    let handle = NioConnectionHandle {
        conn: Arc::clone(&job.conn),
    };
    if job.session.closed.load(Ordering::Acquire)
        || job.conn.peer_closed.load(Ordering::Acquire)
        || job.conn.close_requested.load(Ordering::Acquire)
    {
        complete(&handle, job.generation, NativeCommandAction::Close);
        return;
    }
    let entry = sessions.entry(job.session.id).or_insert_with(|| {
        let seed = job
            .session
            .seed
            .lock()
            .unwrap()
            .take()
            .expect("first command owns the authenticated session");
        (Arc::clone(&job.session), seed.activate())
    });
    let action = unsafe {
        dispatch_native_command(
            Pin::new(&mut entry.1),
            std::ptr::from_ref(&handle).cast_mut(),
            job.generation,
            &job.body,
            stack,
        )
    };
    complete(&handle, job.generation, action);
}

pub(crate) fn cancel(conn: &Conn) {
    let Some(session) = conn.native_session.get() else {
        return;
    };
    if !session.closed.swap(true, Ordering::AcqRel) {
        let mut queue = conn.native_queue.state.lock().unwrap();
        queue.cleanup = true;
        conn.native_queue.ready.notify_one();
    }
}

pub(crate) fn deliver(conn: &Arc<Conn>, packet: DecodedPacket, peer_eof: bool) -> bool {
    let session = conn
        .native_session
        .get()
        .expect("authenticated command has a session");
    if peer_eof {
        request_close(conn);
        return true;
    }
    let Some(generation) = begin_worker_request(conn, false) else {
        request_close(conn);
        return true;
    };
    {
        let mut guard = conn.mu.lock().unwrap();
        if !guard.response.begin(generation, packet.seq.wrapping_add(1)) {
            conn.abort_request();
            return false;
        }
    }
    let job = Job {
        conn: Arc::clone(conn),
        session: Arc::clone(session),
        generation,
        body: packet.body,
    };
    if !conn.native_queue.submit(job) {
        let handle = NioConnectionHandle {
            conn: Arc::clone(conn),
        };
        complete(&handle, generation, reject_busy(&handle, generation));
    }
    true
}

fn complete(handle: &NioConnectionHandle, generation: u64, action: NativeCommandAction) {
    let raw = std::ptr::from_ref(handle).cast_mut();
    match action {
        NativeCommandAction::Close => request_close(&handle.conn),
        NativeCommandAction::TransportError => mark_connection_error(&handle.conn),
        _ => {
            // Final publication queues the reply. The reactor resumes reads
            // only after this generation's output has drained.
            if unsafe { nio_response_flush(raw, generation, 1) } != ResponseStatus::Ok {
                mark_connection_error(&handle.conn);
            }
        }
    }
    let prepared = unsafe { nio_prepare_commit(raw, generation, NIO_AUTH_NO_CHANGE) };
    if prepared == 0 {
        unsafe { nio_commit_request(raw, generation) };
    } else {
        mark_connection_error(&handle.conn);
    }
}
