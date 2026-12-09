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
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};

use sql_session::native_client::{
    fresh_challenge, kill_query_target, open_authenticated_connection, ConnectionId, LoginRequest, NativeConnection,
    NativeConnectionCode, NativeConnectionResult, SessionDefaults, MYSQL_COMPATIBILITY_VERSION,
};

use crate::bridge::ffi::ResponseStatus;
use crate::native_dispatch::{
    dispatch_native_command, reject_busy, reply_with_code, status_flags, status_reply,
    NativeCommandAction, PreparedTypes, SERVER_STATUS_AUTOCOMMIT,
};
use crate::platform_stack::{stack_bounds, NativeStackBounds};
use crate::command::COM_QUERY;
use crate::{
    begin_worker_request, commit_response, mark_connection_error, prepare_response,
    nio_response_flush, request_close, Conn, DecodedPacket, NioConnectionHandle,
    NIO_AUTH_NO_CHANGE,
};
use crate::{
    tls_cipher_name, NioGreetingInfo, ParsedLogin, NIO_AUTH_OK, NIO_AUTH_REJECTED,
};

const WORKER_STACK: usize = 4 * 1024 * 1024;
const DEFAULT_QUEUE_DEPTH: usize = 64;
const MAX_QUEUE_DEPTH: usize = 1024;
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
const MAX_COMMAND_BYTES: usize = 16 * 1024 * 1024;
const MAX_WORKERS: usize = 64;

pub(crate) struct NativeWorkers {
    workers: Vec<(Arc<WorkerQueue>, JoinHandle<()>)>,
}

pub(crate) struct SessionSlot {
    id: u32,
    account: u64,
    transport: Weak<Conn>,
    closed: Arc<AtomicBool>,
    active_query: Mutex<Option<Arc<AtomicBool>>>,
    status: AtomicU16,
    clear_diagnostics: AtomicBool,
}

type LiveSessions = Arc<Mutex<HashMap<u32, Weak<SessionSlot>>>>;

pub(crate) struct PendingLogin {
    connection_id: Box<ConnectionId>,
    challenge: [u8; 20],
    peer: String,
}

enum JobKind {
    Login(ParsedLogin),
    Command(Arc<SessionSlot>),
    ResumeWrite(Arc<SessionSlot>),
}

struct Job {
    conn: Arc<Conn>,
    kind: JobKind,
    generation: u64,
    body: Vec<u8>,
    received: sql_session::native_client::StatementTime,
}

pub(crate) fn greet(conn: &Conn, greeting: &mut NioGreetingInfo) -> bool {
    let Some(challenge) = fresh_challenge() else {
        return false;
    };
    let connection_id = Box::new(ConnectionId::acquire());
    let id = connection_id.value();
    if id == 0 {
        return false;
    }
    let guard = conn.mu.lock().unwrap();
    let peer = match guard.sock.peer_addr() {
        Ok(Some(address)) => address.ip().to_string(),
        Ok(None) => "unix:".into(),
        Err(_) => return false,
    };
    drop(guard);
    *conn.native_login.lock().unwrap() = Some(PendingLogin {
        connection_id,
        challenge,
        peer,
    });
    let version = MYSQL_COMPATIBILITY_VERSION;
    greeting.version[..version.len()].copy_from_slice(version);
    greeting.version_len = version.len() as i64;
    greeting.scramble = challenge;
    greeting.status_flags = u16::from(conn.native_queue.defaults.autocommit()) * SERVER_STATUS_AUTOCOMMIT;
    greeting.sessid = id;
    true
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
    defaults: SessionDefaults,
    live_sessions: LiveSessions,
}

impl NativeWorkers {
    pub(crate) fn start(defaults: SessionDefaults) -> io::Result<Self> {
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
        let live_sessions = LiveSessions::default();
        for index in 0..count {
            let queue = Arc::new(WorkerQueue {
                state: Mutex::new(QueueState::default()),
                ready: Condvar::new(),
                capacity,
                defaults,
                live_sessions: Arc::clone(&live_sessions),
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

    fn requeue_write(&self, job: Job) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return false;
        }
        // The worker may return its current job even when new requests filled
        // the queue. Only this worker can use the extra slot.
        state.queued_bytes += job.body.len();
        state.jobs.push_back(job);
        true
    }

    fn run(&self, stack: NativeStackBounds) {
        let mut sessions = HashMap::<u32, WorkerSession>::new();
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
                        complete(
                            &handle,
                            job.generation,
                            NativeCommandAction::Close,
                            NIO_AUTH_NO_CHANGE,
                        );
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
                sessions.retain(|_, session| {
                    if session.slot.closed.load(Ordering::Acquire) {
                        let _ = session.connection.native_disconnect();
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
        for (_, mut session) in sessions {
            let _ = session.connection.native_disconnect();
        }
    }
}

struct WorkerSession {
    slot: Arc<SessionSlot>,
    connection: NativeConnection,
    prepared_types: PreparedTypes,
}

fn process(
    job: Job,
    stack: &NativeStackBounds,
    sessions: &mut HashMap<u32, WorkerSession>,
) {
    let handle = NioConnectionHandle {
        conn: Arc::clone(&job.conn),
    };
    let generation = job.generation;
    if job.conn.peer_closed.load(Ordering::Acquire)
        || job.conn.close_requested.load(Ordering::Acquire)
    {
        complete(
            &handle,
            generation,
            NativeCommandAction::Close,
            NIO_AUTH_NO_CHANGE,
        );
        return;
    }
    let body = match &job.kind {
        JobKind::ResumeWrite(_) => None,
        _ => Some(job.body.as_slice()),
    };
    let (action, auth) = match job.kind {
        JobKind::Command(slot) | JobKind::ResumeWrite(slot) => {
            let action = if slot.closed.load(Ordering::Acquire) {
                NativeCommandAction::Close
            } else if let Some(session) = sessions.get_mut(&slot.id) {
                if body.is_some() {
                    let signal = Arc::new(AtomicBool::new(false));
                    *slot.active_query.lock().unwrap() = Some(Arc::clone(&signal));
                    job.conn.mu.lock().unwrap().response.query_cancelled = Some(Arc::clone(&signal));
                    session.connection.set_query_cancel_signal(Some(signal));
                    if slot.clear_diagnostics.swap(false, Ordering::AcqRel) {
                        session.connection.clear_diagnostics();
                    }
                }
                dispatch_native_command(&mut session.connection, &mut session.prepared_types, &handle, generation, body, stack, job.received)
            } else {
                NativeCommandAction::TransportError
            };
            match action {
                NativeCommandAction::RetryWrite => {
                    let job = Job { kind: JobKind::ResumeWrite(Arc::clone(&slot)), ..job };
                    if handle.conn.native_queue.requeue_write(job) {
                        return;
                    }
                    clear_active_query(sessions.get_mut(&slot.id));
                    (NativeCommandAction::Close, NIO_AUTH_NO_CHANGE)
                }
                action => {
                    clear_active_query(sessions.get_mut(&slot.id));
                    (action, NIO_AUTH_NO_CHANGE)
                }
            }
        }
        JobKind::Login(parsed) => {
            let (accepted, auth) = match authenticate(&job.conn, parsed, &job.body) {
                Ok(mut connection) => {
                    let id = connection.connection_id();
                    let status = status_flags(&connection);
                    let session = Arc::new(SessionSlot {
                        id,
                        account: connection.account_id(),
                        transport: Arc::downgrade(&job.conn),
                        closed: Arc::new(AtomicBool::new(false)),
                        active_query: Mutex::new(None),
                        status: AtomicU16::new(status),
                        clear_diagnostics: AtomicBool::new(false),
                    });
                    if job.conn.native_session.set(Arc::clone(&session)).is_err() {
                        complete(
                            &handle,
                            generation,
                            NativeCommandAction::TransportError,
                            NIO_AUTH_NO_CHANGE,
                        );
                        return;
                    }
                    connection.attach_close_signal(Arc::clone(&session.closed));
                    job.conn.native_queue.live_sessions.lock().unwrap().insert(id, Arc::downgrade(&session));
                    sessions.insert(id, WorkerSession { slot: session, connection, prepared_types: PreparedTypes::new() });
                    job.conn
                        .max_packet_size
                        .store(MAX_COMMAND_BYTES, Ordering::Release);
                    if job.conn.peer_closed.load(Ordering::Acquire)
                        || job.conn.close_requested.load(Ordering::Acquire)
                    {
                        cancel(&job.conn);
                    }
                    (Ok(status), NIO_AUTH_OK)
                }
                Err(error) => (Err(error), NIO_AUTH_REJECTED),
            };
            (status_reply(&handle, generation, accepted), auth)
        }
    };
    complete(&handle, generation, action, auth);
}

fn clear_active_query(session: Option<&mut WorkerSession>) {
    if let Some(session) = session {
        session.slot.active_query.lock().unwrap().take();
        session.connection.set_query_cancel_signal(None);
        session.slot.status.store(status_flags(&session.connection), Ordering::Release);
    }
}

fn authenticate(
    conn: &Conn,
    parsed: ParsedLogin,
    body: &[u8],
) -> Result<NativeConnection, NativeConnectionResult> {
    let pending = conn
        .native_login
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| reply_with_code(NativeConnectionCode::Internal))?;
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_micros()).ok())
        .ok_or_else(|| reply_with_code(NativeConnectionCode::Internal))?;
    let (tls, cipher, certificate) = {
        let mut guard = conn.mu.lock().unwrap();
        if let Some(tls) = guard.tls.as_mut() {
            tls.ensure_peer_cert_info();
            let cipher = tls
                .conn
                .negotiated_cipher_suite()
                .and_then(|suite| tls_cipher_name(suite.suite()));
            (true, cipher.unwrap_or(b""), tls.peer_cert_info.clone())
        } else {
            (false, &b""[..], None)
        }
    };
    let field = |(offset, len): (i32, i32)| {
        let offset = usize::try_from(offset).ok()?;
        let end = offset.checked_add(usize::try_from(len).ok()?)?;
        body.get(offset..end)
    };
    let optional_field = |range| {
        if range == (0, -1) { Some(&b""[..]) } else { field(range) }
    };
    let malformed = || reply_with_code(NativeConnectionCode::LoginDenied);
    let request = LoginRequest {
        username: field(parsed.user).ok_or_else(malformed)?,
        peer: pending.peer.as_bytes(),
        response: field(parsed.auth).ok_or_else(malformed)?,
        scramble: &pending.challenge,
        auth_plugin: optional_field(parsed.plugin).ok_or_else(malformed)?,
        cipher,
        issuer: certificate.as_ref().map_or(b"", |peer| &peer.issuer),
        subject: certificate.as_ref().map_or(b"", |peer| &peer.subject),
        common_name: certificate.as_ref().map_or(b"", |peer| &peer.common_name),
        invited_common_names: &conn.invited_common_names,
        now_us,
        collation: parsed.charset.into(),
        starting: false,
        tls,
        peer_certificate: certificate.is_some(),
        verified_certificate: certificate.is_some(),
        certificate_details_valid: certificate.as_ref().is_some_and(|peer| peer.valid),
    };
    open_authenticated_connection(
        pending.connection_id,
        &request,
        optional_field(parsed.db).ok_or_else(malformed)?,
        conn.native_queue.defaults,
    )
}

pub(crate) fn cancel(conn: &Conn) {
    let Some(session) = conn.native_session.get() else {
        return;
    };
    if !session.closed.swap(true, Ordering::AcqRel) {
        let mut live = conn.native_queue.live_sessions.lock().unwrap();
        if live.get(&session.id).is_some_and(|current| current.as_ptr() == Arc::as_ptr(session)) {
            live.remove(&session.id);
        }
        drop(live);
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
    submit(
        conn,
        packet,
        peer_eof,
        JobKind::Command(Arc::clone(session)),
    )
}

pub(crate) fn deliver_login(
    conn: &Arc<Conn>,
    packet: DecodedPacket,
    peer_eof: bool,
    login: ParsedLogin,
) -> bool {
    submit(conn, packet, peer_eof, JobKind::Login(login))
}

fn submit(conn: &Arc<Conn>, packet: DecodedPacket, peer_eof: bool, kind: JobKind) -> bool {
    let received = sql_session::native_client::StatementTime::capture();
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
    let auth = if matches!(kind, JobKind::Login(_)) {
        NIO_AUTH_REJECTED
    } else {
        NIO_AUTH_NO_CHANGE
    };
    if let JobKind::Command(session) = &kind {
        if let [COM_QUERY, sql @ ..] = packet.body.as_slice() {
            if let Some(target) = kill_query_target(sql) {
                let handle = NioConnectionHandle { conn: Arc::clone(conn) };
                let result = cancel_query(session, target, &conn.native_queue.live_sessions);
                complete(&handle, generation, status_reply(&handle, generation, result), auth);
                return true;
            }
        }
    }
    let job = Job {
        conn: Arc::clone(conn),
        kind,
        generation,
        body: packet.body,
        received,
    };
    if !conn.native_queue.submit(job) {
        let handle = NioConnectionHandle {
            conn: Arc::clone(conn),
        };
        complete(&handle, generation, reject_busy(&handle, generation), auth);
    }
    true
}

fn cancel_query(requester: &SessionSlot, id: u32, directory: &LiveSessions) -> Result<u16, NativeConnectionResult> {
    requester.clear_diagnostics.store(true, Ordering::Release);
    let target = directory.lock().unwrap().get(&id).and_then(Weak::upgrade)
        .filter(|session| !session.closed.load(Ordering::Acquire));
    let Some(target) = target else {
        return Err(NativeConnectionResult {
            engine_error: -4174,
            error_message: format!("Unknown thread id: {id}").into_bytes(),
            ..reply_with_code(NativeConnectionCode::Engine)
        });
    };
    if target.account != requester.account {
        return Err(NativeConnectionResult {
            engine_error: -5251,
            error_message: format!("You are not owner of thread {id}").into_bytes(),
            ..reply_with_code(NativeConnectionCode::Engine)
        });
    }
    if let Some(signal) = target.active_query.lock().unwrap().as_ref() {
        signal.store(true, Ordering::Release);
        if let Some(conn) = target.transport.upgrade() {
            let _response = conn.mu.lock().unwrap();
            conn.write_done.notify_all();
        }
    }
    Ok(requester.status.load(Ordering::Acquire))
}

fn complete(handle: &NioConnectionHandle, generation: u64, action: NativeCommandAction, auth: i32) {
    let raw = std::ptr::from_ref(handle).cast_mut();
    match action {
        NativeCommandAction::RetryWrite => unreachable!("retry keeps the request open"),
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
    if prepare_response(handle, generation, auth) == 0 {
        commit_response(handle, generation);
    } else {
        mark_connection_error(&handle.conn);
    }
}
