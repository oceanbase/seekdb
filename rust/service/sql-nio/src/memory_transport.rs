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

//! In-process MySQL connection admission and CXX buffer handling.
use crate::*;
use std::io::{self, ErrorKind};
use std::num::NonZeroUsize;

pub struct MemoryClient(nio::memory::Client);

// A caller buffer length that is non-negative, fits isize, and does not wrap the
// address space; a non-empty buffer must not be null.
fn checked_bytes_len(data: *const c_char, len: i64) -> Option<usize> {
    let len = usize::try_from(len).ok()?;
    if len > isize::MAX as usize
        || (len != 0 && (data.is_null() || (data as usize).checked_add(len).is_none()))
    {
        return None;
    }
    Some(len)
}

/// # Safety
/// The reactor remains live during this call; its destruction cannot race it.
pub unsafe fn memory_connect(
    reactor: *const reactor::NioReactor,
    capacity: usize,
) -> *mut MemoryClient {
    let Some(reactor) = (unsafe { reactor.as_ref() }) else {
        return std::ptr::null_mut();
    };
    let Some(capacity) = NonZeroUsize::new(capacity).filter(|value| value.get() <= 16 * 1024 * 1024) else {
        return std::ptr::null_mut();
    };
    if reactor.stop.load(Ordering::Acquire) {
        return std::ptr::null_mut();
    }
    let peer = &reactor.memory_peers
        [reactor.next_memory_peer.fetch_add(1, Ordering::Relaxed) % reactor.memory_peers.len()];
    let mut incoming = peer.incoming.lock().unwrap();
    if incoming.len() >= reactor::HANDOFF_CAP
        || reactor.stop.load(Ordering::Acquire)
        || incoming.try_reserve(1).is_err()
    {
        return std::ptr::null_mut();
    }
    let (stream, client) = nio::memory::pair(capacity);
    incoming.push(stream);
    drop(incoming);
    let _ = peer.waker.wake();
    Box::into_raw(Box::new(MemoryClient(client)))
}

fn io_result(result: io::Result<usize>) -> i64 {
    match result {
        Ok(n) => n as i64,
        Err(e) if e.kind() == ErrorKind::WouldBlock => -2,
        Err(_) => -1,
    }
}

/// # Safety
/// `client` remains live during the call and `buffer` is readable for `length` bytes.
pub unsafe fn memory_write(client: *const MemoryClient, buffer: *const c_char, length: i64) -> i64 {
    let Some(client) = (unsafe { client.as_ref() }) else {
        return -1;
    };
    let Some(length) = checked_bytes_len(buffer, length) else {
        return -1;
    };
    if length == 0 {
        return 0;
    }
    io_result(client.0.write(unsafe {
        std::slice::from_raw_parts(buffer.cast(), length)
    }))
}
/// # Safety
/// `client` remains live during the call and `buffer` is writable for `length` bytes.
pub unsafe fn memory_read(client: *const MemoryClient, buffer: *mut c_char, length: i64) -> i64 {
    let Some(client) = (unsafe { client.as_ref() }) else {
        return -1;
    };
    let Some(length) = checked_bytes_len(buffer, length) else {
        return -1;
    };
    if length == 0 {
        return 0;
    }
    io_result(client.0.read(unsafe {
        std::slice::from_raw_parts_mut(buffer.cast(), length)
    }))
}
/// # Safety
/// `client` is null or is a live client destroyed once, with no concurrent calls.
pub unsafe fn memory_close(client: *mut MemoryClient) {
    if !client.is_null() {
        drop(unsafe { Box::from_raw(client) });
    }
}
