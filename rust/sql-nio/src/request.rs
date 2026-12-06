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

pub(crate) fn next_request_ticket() -> Option<u64> {
    NEXT_REQUEST_TICKET
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            (current < usize::MAX as u64).then(|| current + 1)
        })
        .ok()
}

pub(crate) fn begin_worker_request(conn: &Arc<Conn>, allow_current_peer_eof: bool) -> Option<u64> {
    let _gate = conn.request_gate.lock().unwrap();
    if conn.close_requested.load(Ordering::Acquire)
        || conn.err.load(Ordering::Acquire)
        || conn.request_is_busy()
        || (!allow_current_peer_eof && conn.peer_closed.load(Ordering::Acquire))
    {
        return None;
    }
    let generation = next_request_ticket()?;
    conn.request_generation.store(generation, Ordering::Release);
    conn.begin_request();
    Some(generation)
}

pub(crate) fn valid_request_generation(conn: &Conn, generation: u64) -> bool {
    generation != 0
        && conn.request_is_busy()
        && conn.request_generation.load(Ordering::Acquire) == generation
}

pub(crate) fn flush_buffer_locked(conn: &Arc<Conn>, g: &mut ConnInner) -> bool {
    if g.tls.is_some() {
        flush_tls_locked(conn, g)
    } else {
        flush_plain_locked(conn, g)
    }
}

pub(crate) fn flush_plain_locked(conn: &Arc<Conn>, g: &mut ConnInner) -> bool {
    while !g.output_is_empty() {
        let result = {
            let start = g.out_pos;
            let sock = &mut g.sock;
            let outbuf = &g.outbuf;
            sock.write(&outbuf[start..])
        };
        match result {
            Ok(0) => break,
            Ok(n) => g.out_pos += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return fail_flush_locked(conn, g),
        }
    }
    let drained = g.output_is_empty();
    if drained {
        g.clear_transport_output();
    }
    drained
}

pub(crate) fn fail_flush_locked(conn: &Arc<Conn>, g: &mut ConnInner) -> bool {
    conn.err.store(true, Ordering::Release);
    g.clear_output();
    conn.write_done.notify_all();
    request_close(conn);
    true
}

pub(crate) fn flush_request(conn: &Arc<Conn>, generation: u64) -> Option<bool> {
    let mut g = conn.mu.lock().unwrap();
    valid_request_generation(conn, generation).then(|| flush_buffer_locked(conn, &mut g))
}

pub(crate) fn prepare_response(
    handle: &NioConnectionHandle,
    generation: u64,
    auth_outcome: c_int,
) -> c_int {
    let conn = &handle.conn;
    if conn.close_notified.load(Ordering::Acquire) {
        return -1;
    }
    let mut g = conn.mu.lock().unwrap();
    if !valid_request_generation(conn, generation) {
        return -1;
    }
    let mut invalid_completion = false;
    match g.final_response {
        FinalResponseState::Idle => {}
        FinalResponseState::Staged {
            generation: staged_generation,
        } if staged_generation == generation => {}
        FinalResponseState::Prepared(continuation)
        | FinalResponseState::Committed(continuation)
        | FinalResponseState::CompletionQueued(continuation)
            if continuation.generation == generation =>
        {
            return -1;
        }
        FinalResponseState::Staged { .. }
        | FinalResponseState::Prepared(_)
        | FinalResponseState::Committed(_)
        | FinalResponseState::CompletionQueued(_) => invalid_completion = true,
    }
    if !g.response.is_active(generation) {
        invalid_completion = true;
        g.response.repair_for_completion(generation);
    }
    let connection_is_ending = conn.err.load(Ordering::Acquire)
        || conn.peer_closed.load(Ordering::Acquire)
        || conn.close_requested.load(Ordering::Acquire);
    let missing_final_flush = g.final_response == FinalResponseState::Idle
        && (!connection_is_ending || !g.response.batch.is_empty());
    let staged_with_unpublished_bytes = matches!(
        g.final_response,
        FinalResponseState::Staged {
            generation: staged_generation
        } if staged_generation == generation
    ) && !g.response.batch.is_empty();
    invalid_completion |= missing_final_flush || staged_with_unpublished_bytes;
    let auth_outcome = match auth_outcome {
        NIO_AUTH_NO_CHANGE => AuthOutcome::NoChange,
        NIO_AUTH_OK => AuthOutcome::AuthOk,
        NIO_AUTH_REJECTED => AuthOutcome::Rejected,
        NIO_AUTH_SWITCH_SENT => AuthOutcome::AuthSwitchSent {
            expected_seq: g.response.next_mysql_seq,
        },
        _ => {
            conn.err.store(true, Ordering::Release);
            g.clear_output();
            invalid_completion = true;
            AuthOutcome::NoChange
        }
    };
    if invalid_completion {
        conn.err.store(true, Ordering::Release);
        g.clear_output();
    } else if g.final_response == FinalResponseState::Idle {
        g.response.clear_batch();
    }
    g.final_response = FinalResponseState::Prepared(RequestContinuation {
        generation,
        auth_outcome,
    });
    drop(g);
    if invalid_completion {
        conn.write_done.notify_all();
        request_close(conn);
    }
    0
}

/// Commit the prepared response generation. Non-empty output is handed to the
/// owning reactor so the SQL-NIO threads perform socket writes.
pub(crate) fn commit_response(handle: &NioConnectionHandle, generation: u64) {
    let conn = &handle.conn;
    if conn.close_notified.load(Ordering::Acquire) {
        return;
    }
    let committed = {
        let mut g = conn.mu.lock().unwrap();
        if !valid_request_generation(conn, generation) {
            return;
        }
        match g.final_response {
            FinalResponseState::Prepared(continuation) if continuation.generation == generation => {
                g.final_response = FinalResponseState::Committed(continuation);

                let completed = take_final_completion_locked(&mut g);
                let finished = completed
                    .and_then(|generation| finish_worker_request_locked(conn, &mut g, generation));
                Some((completed, finished))
            }
            FinalResponseState::Idle
            | FinalResponseState::Staged { .. }
            | FinalResponseState::Prepared(_)
            | FinalResponseState::Committed(_)
            | FinalResponseState::CompletionQueued(_) => None,
        }
    };
    let (completed, finished) = match committed {
        Some(committed) => committed,
        None => return,
    };
    if let Some(finished) = finished {
        publish_finish(conn, finished);
    } else if let Some(generation) = completed {
        finish_worker_request(conn, generation);
    } else {
        let queue_was_empty = {
            let mut commits = conn.commits.lock().unwrap();
            let was_empty = commits.is_empty();
            commits.push(QueuedCompletion {
                token: conn.token,
                generation,
            });
            was_empty
        };
        if queue_was_empty && conn.reactor_polling.load(Ordering::Acquire) {
            let _ = conn.waker.wake();
        }
    }
}

pub(crate) fn take_final_completion_locked(g: &mut ConnInner) -> Option<u64> {
    if g.transport_is_idle() {
        if let FinalResponseState::Committed(continuation) = g.final_response {
            g.final_response = FinalResponseState::CompletionQueued(continuation);
            return Some(continuation.generation);
        }
    }
    None
}

pub(crate) fn arm_writable(conn: &Arc<Conn>, generation: Option<u64>) -> bool {
    let (ok, async_completed, failed) = {
        let mut g = conn.mu.lock().unwrap();
        if generation.is_some_and(|generation| !valid_request_generation(conn, generation)) {
            return false;
        } else if conn.err.load(Ordering::Acquire) {
            g.clear_output();
            let completed = take_final_completion_locked(&mut g);
            (false, completed, true)
        } else if g.want_write {
            (true, None, false)
        } else if conn
            .reg
            .reregister(
                &mut g.sock,
                conn.token,
                Interest::READABLE | Interest::WRITABLE,
            )
            .is_ok()
        {
            g.want_write = true;
            (true, None, false)
        } else {
            conn.err.store(true, Ordering::Release);
            g.want_write = false;
            g.clear_output();
            let completed = take_final_completion_locked(&mut g);
            (false, completed, true)
        }
    };
    if failed {
        conn.write_done.notify_all();
        if let Some(generation) = async_completed {
            conn.completions.lock().unwrap().push(QueuedCompletion {
                token: conn.token,
                generation,
            });
        }
        request_close(conn);
        let _ = conn.waker.wake();
    }
    ok
}

pub(crate) fn finish_worker_request_locked(
    conn: &Arc<Conn>,
    g: &mut ConnInner,
    generation: u64,
) -> Option<FinishOutcome> {
    let continuation = match g.final_response {
        FinalResponseState::CompletionQueued(continuation)
            if continuation.generation == generation
                && conn.request_is_busy()
                && conn.request_generation.load(Ordering::Acquire) == generation =>
        {
            continuation
        }
        _ => return None,
    };
    if !g.response.finish(generation) {
        conn.err.store(true, Ordering::Release);
        g.clear_output();
    }
    g.final_response = FinalResponseState::Idle;
    let next_read = match continuation.auth_outcome {
        AuthOutcome::NoChange => g.read_state,
        AuthOutcome::AuthOk => ReadState::Command,
        AuthOutcome::Rejected => ReadState::Login,
        AuthOutcome::AuthSwitchSent { expected_seq } => ReadState::ChangeUserAuth { expected_seq },
    };
    g.read_state = next_read;
    if !matches!(next_read, ReadState::ChangeUserAuth { .. }) {
        g.next_comp_seq = 0;
    }
    let readable_edge = conn.finish_request();
    Some(FinishOutcome {
        buffered_input: g.rpos < g.inbuf.len()
            || g.inner_rpos < g.inner_buf.len()
            || g.drain_stopped_at_budget
            || g.tls_plaintext_buffered(),
        readable_edge,
        rejected: continuation.auth_outcome == AuthOutcome::Rejected,
    })
}

pub(crate) fn publish_finish(conn: &Arc<Conn>, finished: FinishOutcome) {
    if finished.rejected || conn.err.load(Ordering::Acquire)
        || conn.peer_closed.load(Ordering::Acquire)
        || conn.close_requested.load(Ordering::Acquire)
    {
        request_close(conn);
    } else if finished.buffered_input || finished.readable_edge {
        let queue_was_empty = {
            let mut ready = conn.ready.lock().unwrap();
            let was_empty = ready.is_empty();
            ready.push(conn.token);
            was_empty
        };
        if queue_was_empty && conn.reactor_polling.load(Ordering::Acquire) {
            let _ = conn.waker.wake();
        }
    }
}

pub(crate) fn finish_worker_request(conn: &Arc<Conn>, generation: u64) {
    let finished = {
        let mut g = conn.mu.lock().unwrap();
        finish_worker_request_locked(conn, &mut g, generation)
    };
    if let Some(finished) = finished {
        publish_finish(conn, finished);
    }
}
