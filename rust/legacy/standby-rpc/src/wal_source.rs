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

use crate::bridge::ffi::{open_wal_read, FetchedWalGroup, Frame, Trace};
use crate::Writer;

const INVALID_ARGUMENT: i32 = -4002;
const ITER_END: i32 = -4008;
const ALLOCATE_MEMORY_FAILED: i32 = -4013;
const CANCELED: i32 = -4072;
const OUT_OF_LOWER_BOUND: i32 = -4233;
const OUT_OF_UPPER_BOUND: i32 = -4234;
const MAX_FETCH_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn copy_wal_group_bytes(source: &[u8], bytes: &mut Vec<u8>) -> i32 {
    bytes.clear();
    if bytes.try_reserve(source.len()).is_err() {
        return ALLOCATE_MEMORY_FAILED;
    }
    bytes.extend_from_slice(source);
    0
}

pub(super) fn serve(request: Frame, trace: &Trace, writer: &Writer) -> i32 {
    serve_batch(request, trace, writer).err().unwrap_or(0)
}

fn check(code: i32) -> Result<(), i32> {
    if code == 0 {
        Ok(())
    } else {
        Err(code)
    }
}

fn serve_batch(request: Frame, trace: &Trace, writer: &Writer) -> Result<(), i32> {
    let start_lsn = request.start_lsn;
    let max_bytes = request.max_bytes;
    if max_bytes > MAX_FETCH_BYTES || (max_bytes != 0 && start_lsn == u64::MAX) {
        return Err(INVALID_ARGUMENT);
    }
    let mut code = 0;
    let mut physical = open_wal_read(trace, &mut code);
    check(code)?;
    let Some(mut physical) = physical.as_mut() else {
        // The engine may still be bringing its storage modules online.
        return Ok(());
    };

    if max_bytes != 0 {
        let (mut begin_lsn, mut end_lsn) = (0, 0);
        check(physical.position(&mut begin_lsn, &mut end_lsn))?;
        if start_lsn < begin_lsn {
            return Err(OUT_OF_LOWER_BOUND);
        }
        if start_lsn > end_lsn {
            return Err(OUT_OF_UPPER_BOUND);
        }
        if start_lsn < end_lsn {
            check(physical.as_mut().seek(start_lsn))?;
            let mut sent = 0;
            while sent < max_bytes {
                if writer.cancelled() {
                    return Err(CANCELED);
                }
                let mut group = FetchedWalGroup {
                    source_lsn: 0,
                    source_scn: 0,
                    zero_padding_before: 0,
                    bytes: Vec::new(),
                };
                let code = physical.as_mut().next(&mut group);
                if code == ITER_END {
                    break;
                }
                check(code)?;
                let size = group.bytes.len() as u64;
                let frame = Frame {
                    size,
                    buf: group.bytes,
                    source_lsn: group.source_lsn,
                    end_scn: group.source_scn,
                    zero_padding_before: group.zero_padding_before,
                    ..Frame::empty()
                };
                if !writer.write(frame) {
                    return Err(CANCELED);
                }
                sent += size;
            }
        }
    }

    let mut end_scn = 0;
    check(physical.end_scn(&mut end_scn))?;
    if !writer.write(Frame {
        end_scn,
        ..Frame::empty()
    }) {
        return Err(CANCELED);
    }
    Ok(())
}
