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

use crate::bridge::ffi::{FetchedWalBatch, FetchedWalGroup, Frame, Method, WalSource};
use crate::{create_client, RPC_ERROR};
use std::net::{IpAddr, SocketAddr};

const INVALID_ARGUMENT: i32 = -4002;
const ALLOCATE_MEMORY_FAILED: i32 = -4013;
const INVALID_DATA: i32 = -4070;
const FETCH_TIMEOUT_US: u64 = 10_000_000;
const FETCH_BATCH_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOG_SCN: u64 = (1 << 62) - 1;

pub(super) fn select_wal_source(source: &[u8]) -> WalSource {
    let mut selected = WalSource {
        address: String::new(),
        ip: [0; 16],
        port: 0,
        ipv6: false,
        code: 0,
    };
    match parse_restore_source(source) {
        Ok(Some(address)) => {
            match address.ip() {
                IpAddr::V4(ip) => selected.ip[..4].copy_from_slice(&ip.octets()),
                IpAddr::V6(ip) => {
                    selected.ip = ip.octets();
                    selected.ipv6 = true;
                }
            }
            selected.port = address.port();
            selected.address = address.to_string();
        }
        Ok(None) => {}
        Err(code) => selected.code = code,
    }
    selected
}

/// Select the configured literal address used for standby restore and WAL pulls.
pub fn parse_restore_source(source: &[u8]) -> Result<Option<SocketAddr>, i32> {
    let source = std::str::from_utf8(source)
        .map_err(|_| INVALID_ARGUMENT)?
        .trim_matches(|ch: char| ch.is_ascii_whitespace());
    if source.is_empty() {
        return Ok(None);
    }
    let prefix = "SERVICE=";
    let address = if source
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        let tail = source[prefix.len()..].trim_start_matches(|ch: char| ch.is_ascii_whitespace());
        let end = tail
            .find(|ch: char| ch.is_ascii_whitespace() || ch == ';')
            .unwrap_or(tail.len());
        &tail[..end]
    } else {
        if source
            .bytes()
            .any(|ch| ch.is_ascii_whitespace() || ch == b'=' || ch == b';')
        {
            return Err(INVALID_ARGUMENT);
        }
        source
    };
    let (host, port) = address.rsplit_once(':').ok_or(INVALID_ARGUMENT)?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .parse::<IpAddr>()
        .map_err(|_| INVALID_ARGUMENT)?;
    let port = port.parse::<u16>().map_err(|_| INVALID_ARGUMENT)?;
    if port == 0 || host.is_unspecified() {
        return Err(INVALID_ARGUMENT);
    }
    Ok(Some(SocketAddr::new(host, port)))
}

pub(super) fn fetch_wal_batch(
    source: &str,
    tls: bool,
    start_lsn: u64,
    trace: &str,
    max_group_bytes: usize,
) -> FetchedWalBatch {
    match fetch(source, tls, start_lsn, trace, max_group_bytes) {
        Ok(groups) => FetchedWalBatch { groups, code: 0 },
        Err(code) => FetchedWalBatch {
            groups: Vec::new(),
            code,
        },
    }
}

fn fetch(
    source: &str,
    tls: bool,
    start_lsn: u64,
    trace: &str,
    max_group_bytes: usize,
) -> Result<Vec<FetchedWalGroup>, i32> {
    if start_lsn == u64::MAX {
        return Err(INVALID_ARGUMENT);
    }
    let client = create_client(source, tls).map_err(|_| RPC_ERROR)?;
    let request = Frame {
        start_lsn,
        max_bytes: FETCH_BATCH_BYTES,
        ..Frame::empty()
    };
    let stream = client.open_stream(Method::fetch_log, request, trace, FETCH_TIMEOUT_US);
    let mut groups = Vec::new();
    let mut size = 0;
    loop {
        let received = stream.receive();
        if received.error != 0 {
            return Err(received.error);
        }
        if !received.present {
            return Ok(groups);
        }
        let frame = received.frame;
        if frame.size == 0 {
            continue;
        }
        if frame.source_lsn == u64::MAX || frame.size != frame.buf.len() as u64 {
            return Err(INVALID_DATA);
        }
        if frame.end_scn > MAX_LOG_SCN || frame.buf.len() > max_group_bytes {
            return Err(INVALID_ARGUMENT);
        }
        // The sender may exceed the byte target by the last group.
        if size >= FETCH_BATCH_BYTES {
            return Err(INVALID_DATA);
        }
        size += frame.size;
        groups.try_reserve(1).map_err(|_| ALLOCATE_MEMORY_FAILED)?;
        groups.push(FetchedWalGroup {
            source_lsn: frame.source_lsn,
            source_scn: frame.end_scn,
            zero_padding_before: frame.zero_padding_before,
            bytes: frame.buf,
        });
    }
}
