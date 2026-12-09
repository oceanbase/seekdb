// Copyright (c) 2025 OceanBase.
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

use crate::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadState {
    Login,
    Command,
    ChangeUserAuth { expected_seq: u8 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuthOutcome {
    NoChange,
    AuthOk,
    Rejected,
    AuthSwitchSent { expected_seq: u8 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RequestContinuation {
    pub(crate) generation: u64,
    pub(crate) auth_outcome: AuthOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FinalResponseState {
    Idle,
    Staged { generation: u64 },
    Prepared(RequestContinuation),
    Committed(RequestContinuation),
    CompletionQueued(RequestContinuation),
}

pub(crate) struct ResponseWriter {
    pub(crate) active_generation: u64,
    pub(crate) next_mysql_seq: u8,
    pub(crate) batch: Vec<u8>,
    pub(crate) buffer_limit: Option<usize>,
    pub(crate) write_deadline: Option<std::time::Instant>,
    pub(crate) query_cancelled: Option<Arc<AtomicBool>>,
    pub(crate) published: bool,
}

impl ResponseWriter {
    pub(crate) fn new() -> Self {
        Self {
            active_generation: 0,
            next_mysql_seq: 0,
            batch: Vec::new(),
            buffer_limit: None,
            write_deadline: None,
            query_cancelled: None,
            published: false,
        }
    }

    pub(crate) fn begin(&mut self, generation: u64, next_mysql_seq: u8) -> bool {
        if generation == 0 || self.active_generation != 0 || !self.batch.is_empty() {
            return false;
        }
        self.active_generation = generation;
        self.next_mysql_seq = next_mysql_seq;
        self.buffer_limit = None;
        self.write_deadline = None;
        self.query_cancelled = None;
        self.published = false;
        true
    }

    pub(crate) fn is_active(&self, generation: u64) -> bool {
        generation != 0 && self.active_generation == generation
    }

    pub(crate) fn clear_batch(&mut self) {
        self.batch.clear();
        if self.batch.capacity() > RETAINED_RESPONSE_CAPACITY.saturating_mul(4) {
            self.batch.shrink_to(RETAINED_RESPONSE_CAPACITY);
        }
    }

    pub(crate) fn finish(&mut self, generation: u64) -> bool {
        let matched = self.is_active(generation);
        self.clear_batch();
        self.active_generation = 0;
        self.next_mysql_seq = 0;
        self.buffer_limit = None;
        self.write_deadline = None;
        self.query_cancelled = None;
        self.published = false;
        matched
    }

    pub(crate) fn repair_for_completion(&mut self, generation: u64) {
        self.clear_batch();
        self.active_generation = generation;
        self.next_mysql_seq = 0;
        self.buffer_limit = None;
        self.write_deadline = None;
        self.query_cancelled = None;
        self.published = false;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct QueuedCompletion {
    pub(crate) token: Token,
    pub(crate) generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FinishOutcome {
    pub(crate) buffered_input: bool,
    pub(crate) readable_edge: bool,
    pub(crate) rejected: bool,
}

pub(crate) struct NioConnectionHandle {
    pub(crate) conn: Arc<Conn>,
}

pub(crate) struct ConnInner {
    pub(crate) sock: ConnStream,
    pub(crate) tls: Option<Box<TlsSession>>,
    pub(crate) expected_login_seq: u8,
    pub(crate) tls_arm_pending: bool,
    pub(crate) inbuf: Vec<u8>,
    pub(crate) rpos: usize,
    pub(crate) drain_stopped_at_budget: bool,
    pub(crate) outbuf: Vec<u8>,
    pub(crate) out_pos: usize,
    pub(crate) want_write: bool,
    pub(crate) write_waiters: usize,
    pub(crate) final_response: FinalResponseState,
    pub(crate) response: ResponseWriter,
    pub(crate) read_state: ReadState,
    pub(crate) inner_buf: Vec<u8>,
    pub(crate) inner_rpos: usize,
    pub(crate) compressed_wire_bytes: u64,
    pub(crate) initial_body_spare: Vec<u8>,
    pub(crate) req_compressed: bool,
    pub(crate) next_comp_seq: u8,
}

impl ConnInner {
    pub(crate) fn compact_raw_input(&mut self) {
        compact_buf(&mut self.inbuf, &mut self.rpos);
    }

    pub(crate) fn compact_inner_input(&mut self) {
        compact_buf(&mut self.inner_buf, &mut self.inner_rpos);
    }

    pub(crate) fn consume_raw_input(&mut self, amount: usize) {
        consume_input(&mut self.inbuf, &mut self.rpos, amount);
    }

    pub(crate) fn consume_inner_input(&mut self, amount: usize) {
        consume_input(&mut self.inner_buf, &mut self.inner_rpos, amount);
    }

    pub(crate) fn output_is_empty(&self) -> bool {
        self.out_pos >= self.outbuf.len()
    }

    pub(crate) fn transport_is_idle(&self) -> bool {
        self.output_is_empty() && self.tls.as_ref().is_none_or(|t| !t.conn.wants_write())
    }

    pub(crate) fn tls_plaintext_buffered(&self) -> bool {
        self.tls.as_ref().is_some_and(|t| t.plaintext_pending > 0)
    }

    pub(crate) fn compact_output_for_append(&mut self) {
        compact_buf(&mut self.outbuf, &mut self.out_pos);
    }

    pub(crate) fn clear_transport_output(&mut self) {
        self.out_pos = 0;
        trim_empty_buf(&mut self.outbuf);
    }

    pub(crate) fn clear_output(&mut self) {
        self.clear_transport_output();
        self.response.clear_batch();
    }
}

pub(crate) struct Conn {
    pub(crate) token: Token,
    pub(crate) server_caps: u32,
    pub(crate) tls_config: Option<Arc<rustls::ServerConfig>>,
    pub(crate) mu: Mutex<ConnInner>,
    pub(crate) write_done: Condvar,
    pub(crate) reg: Arc<Registry>,
    pub(crate) waker: Arc<Waker>,
    pub(crate) reactor_polling: Arc<AtomicBool>,
    pub(crate) closes: Arc<Mutex<Vec<Token>>>,
    pub(crate) ready: Arc<Mutex<Vec<Token>>>,
    pub(crate) commits: Arc<Mutex<Vec<QueuedCompletion>>>,
    pub(crate) completions: Arc<Mutex<Vec<QueuedCompletion>>>,
    pub(crate) err: AtomicBool,
    pub(crate) peer_closed: AtomicBool,
    pub(crate) max_packet_size: AtomicUsize,
    pub(crate) raw_caps: AtomicU32,
    pub(crate) transport_caps: AtomicU32,


    pub(crate) close_notified: AtomicBool,
    pub(crate) close_requested: AtomicBool,
    pub(crate) request_gate: Mutex<()>,
    pub(crate) request_state: AtomicU8,
    pub(crate) request_generation: AtomicU64,
    pub(crate) native_queue: Arc<crate::native_workers::WorkerQueue>,
    pub(crate) native_session: std::sync::OnceLock<Arc<crate::native_workers::SessionSlot>>,
    pub(crate) native_login: Mutex<Option<crate::native_workers::PendingLogin>>,
    pub(crate) invited_common_names: Arc<[u8]>,
}

impl Conn {

    pub(crate) fn request_is_busy(&self) -> bool {
        self.request_state.load(Ordering::Acquire) & REQUEST_BUSY != 0
    }

    pub(crate) fn defer_read_if_busy(&self) -> bool {
        if self.request_state.load(Ordering::Acquire) & REQUEST_BUSY == 0 {
            return false;
        }
        let previous = self
            .request_state
            .fetch_or(REQUEST_READ_READY, Ordering::AcqRel);
        if previous & REQUEST_BUSY != 0 {
            true
        } else {
            self.request_state
                .fetch_and(!REQUEST_READ_READY, Ordering::AcqRel);
            false
        }
    }

    pub(crate) fn begin_request(&self) {
        debug_assert_eq!(self.request_state.load(Ordering::Acquire), 0);
        self.request_state.store(REQUEST_BUSY, Ordering::Release);
    }

    pub(crate) fn finish_request(&self) -> bool {
        let previous = self
            .request_state
            .fetch_and(!(REQUEST_BUSY | REQUEST_READ_READY), Ordering::AcqRel);
        debug_assert_ne!(previous & REQUEST_BUSY, 0);
        previous & REQUEST_READ_READY != 0
    }

    pub(crate) fn abort_request(&self) {
        self.request_state.store(0, Ordering::Release);
    }

}

pub(crate) fn request_close(conn: &Arc<Conn>) {
    let first = {
        let _gate = conn.request_gate.lock().unwrap();
        !conn.close_requested.swap(true, Ordering::AcqRel)
    };
    if first {
        conn.closes.lock().unwrap().push(conn.token);
    }
    let _ = conn.waker.wake();
}

pub(crate) fn mark_connection_error(conn: &Arc<Conn>) {
    conn.err.store(true, Ordering::Release);
    conn.write_done.notify_all();
    request_close(conn);
}

pub(crate) fn cancel_connection_io(conn: &Arc<Conn>) {
    let async_completed = {
        let mut g = conn.mu.lock().unwrap();
        conn.err.store(true, Ordering::Release);
        g.clear_output();
        take_final_completion_locked(&mut g)
    };
    conn.write_done.notify_all();
    if let Some(generation) = async_completed {
        conn.completions.lock().unwrap().push(QueuedCompletion {
            token: conn.token,
            generation,
        });
    }
    request_close(conn);
}

pub(crate) fn packet_limit(conn: &Arc<Conn>) -> usize {
    conn.max_packet_size
        .load(Ordering::Acquire)
        .clamp(1, MAX_LOGICAL_PAYLOAD)
}

pub(crate) fn mysql_wire_budget(payload_limit: usize) -> usize {
    let payload_limit = payload_limit.min(MAX_LOGICAL_PAYLOAD);
    let frame_count = payload_limit / MAX_PAYLOAD + 1;
    payload_limit.saturating_add(frame_count.saturating_mul(HEADER_SIZE))
}

pub(crate) fn raw_input_budget(conn: &Arc<Conn>, compressed: bool) -> usize {
    if compressed {
        COMPRESS_HEADER_SIZE.saturating_add(MAX_PAYLOAD)
    } else {
        mysql_wire_budget(packet_limit(conn))
    }
}

pub(crate) fn trim_empty_buf(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > RETAINED_INPUT_CAPACITY.saturating_mul(4) {
        buf.shrink_to(RETAINED_INPUT_CAPACITY);
    }
}

pub(crate) fn compact_buf(buf: &mut Vec<u8>, pos: &mut usize) {
    *pos = (*pos).min(buf.len());
    if *pos == buf.len() {
        *pos = 0;
        trim_empty_buf(buf);
    } else if *pos >= RETAINED_INPUT_CAPACITY && *pos >= buf.len() / 2 {
        let remain = buf.len() - *pos;
        buf.copy_within(*pos.., 0);
        buf.truncate(remain);
        *pos = 0;
        let retained = RETAINED_INPUT_CAPACITY.max(remain);
        if buf.capacity() > retained.saturating_mul(4) {
            buf.shrink_to(retained);
        }
    }
}

pub(crate) fn consume_input(buf: &mut Vec<u8>, pos: &mut usize, amount: usize) {
    let available = buf.len().saturating_sub(*pos);
    *pos += amount.min(available);
    compact_buf(buf, pos);
}
