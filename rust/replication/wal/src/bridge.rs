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

use crate::env::Env;
use crate::format::{block_start, copied_bytes, Error, Result};
use crate::stream::{self, Cursor, Next, Stream};
use crate::replay::{self, Claim, FailureKind, Outcome, Policy, Replay, Task, WaitError};
use std::time::{Duration, Instant};

// SAFETY: This is the same opaque Rust Stream exposed by the bridge below.
// Other CXX bridges borrow it under its generated C++ name.
unsafe impl cxx::ExternType for Stream {
    type Id = cxx::type_id!("oceanbase::wal::wal_rs::Stream");
    type Kind = cxx::kind::Opaque;
}

#[cxx::bridge(namespace = "oceanbase::wal::wal_rs")]
mod ffi {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Code {
        Ok,
        Invalid,
        NotInit,
        NotFound,
        End,
        OutLower,
        OutUpper,
        Partial,
        Duplicate,
        Corrupt,
        UnknownVersion,
        Io,
        NoSpace,
        NoMemory,
        Closed,
        LocalAppendDisabled,
        Timeout,
        ApplyPending,
    }

    struct BaseInfo {
        curr_lsn: u64,
        prev_lsn: u64,
        prev_scn: u64,
        prev_log_id: i64,
        prev_accumulated_checksum: u64,
    }

    struct AppendResult {
        code: Code,
        lsn: u64,
        scn: u64,
        end_lsn: u64,
        end_scn: u64,
    }

    struct ImportedGroup {
        source_lsn: u64,
        source_scn: u64,
        zero_padding_before: u32,
        bytes: Vec<u8>,
    }

    struct ImportedGroupResult {
        code: Code,
        group: ImportedGroup,
    }

    struct Progress {
        code: Code,
        begin_scn: u64,
        base_lsn: u64,
        end_lsn: u64,
        end_scn: u64,
        ref_scn: u64,
        used_disk: u64,
        unrecyclable_disk: u64,
        integrity: bool,
    }

    struct ApplyProgress {
        code: Code,
        end_scn: u64,
        has_pending: bool,
    }

    struct BaseInfoResult {
        code: Code,
        info: BaseInfo,
    }

    struct PositionResult {
        code: Code,
        lsn: u64,
        scn: u64,
    }

    struct DiskUsageResult {
        code: Code,
        used: u64,
        total: u64,
    }

    struct ReplayPosition {
        lsn: u64,
        scn: u64,
    }

    struct ReplayProgress {
        next_unapplied: ReplayPosition,
        next_unsubmitted: ReplayPosition,
        max_applied_scn: u64,
        pending_records: usize,
    }

    struct ReplayClaim<'a> {
        code: ReplayClaimCode,
        position: ReplayPosition,
        log_type: i16,
        lane: usize,
        payload: &'a [u8],
    }

    enum ReplayClaimCode {
        Work,
        RefreshBudget,
        Done,
    }

    enum ReplayOutcome {
        Applied,
        Retry,
        Fatal,
        Stopped,
    }

    enum ReplayWaitCode {
        Reached,
        Timeout,
        Stopped,
        RedoError,
        WalError,
        InvalidLog,
    }

    struct ReplayWait {
        code: ReplayWaitCode,
        wal_code: Code,
        redo_code: i32,
        position: ReplayPosition,
    }

    unsafe extern "C++" {
        include!("rust/replication/wal/include/callbacks.h");

        unsafe fn publish_flush_ffi(
            callbacks: *mut u8,
            end_lsn: u64,
            end_scn: u64,
        );
        unsafe fn report_fatal_ffi(
            path: &str,
            operation: &str,
            raw_os_error: i32,
            code: Code,
        );
    }

    extern "Rust" {
        type Env;
        fn create_env(path: &str, disk_soft_target: u64) -> Box<Env>;
        fn start_env_ffi(env: &Env) -> Code;
        fn stop_env_ffi(env: &Env);
        fn create_env_stream_ffi(env: &Env, base: BaseInfo, ref_scn: u64) -> Box<Stream>;
        fn open_env_stream_ffi(env: &Env) -> Box<Stream>;
        fn remove_env_ffi(env: &Env) -> Code;
        fn disk_usage_env_ffi(env: &Env) -> DiskUsageResult;
        fn update_disk_soft_target_env_ffi(env: &Env, disk_soft_target: u64);
        fn disk_soft_target_env_ffi(env: &Env) -> u64;

        type Stream;
        fn status_ffi(stream: &Stream) -> Code;
        fn clone_stream_ffi(stream: &Stream) -> Box<Stream>;
        fn set_local_append_enabled_ffi(stream: &Stream, enabled: bool) -> Code;
        fn wait_fenced_local_append_ffi(stream: &Stream, timeout_us: u64) -> Code;
        unsafe fn set_flush_callback_ffi(
            stream: &Stream,
            callbacks: *mut u8,
        ) -> Code;
        fn set_failure_callback_ffi(stream: &Stream) -> Code;
        fn submit_ffi(stream: &Stream, payload: &[u8], ref_scn: u64) -> AppendResult;
        fn copy_imported_group(
            source_lsn: u64,
            source_scn: u64,
            zero_padding_before: u32,
            bytes: &[u8],
        ) -> ImportedGroupResult;
        fn append_imported_ffi(stream: &Stream, groups: &[ImportedGroup]) -> AppendResult;
        fn progress_ffi(stream: &Stream) -> Progress;
        fn apply_progress_ffi(stream: &Stream) -> ApplyProgress;
        fn base_info_ffi(stream: &Stream, lsn: u64) -> BaseInfoResult;
        fn set_base_lsn_ffi(stream: &Stream, lsn: u64) -> Progress;
        fn locate_by_scn_ffi(stream: &Stream, scn: u64) -> PositionResult;
        fn locate_by_lsn_ffi(stream: &Stream, lsn: u64) -> PositionResult;
        type ReadRetentionHandle;
        fn retain_for_read_ffi(stream: &Stream, lsn: u64) -> Box<ReadRetentionHandle>;
        fn retain_from_base_ffi(stream: &Stream) -> Box<ReadRetentionHandle>;
        fn read_retention_status_ffi(retention: &ReadRetentionHandle) -> Code;
        fn close_ffi(stream: &Stream) -> Code;
        fn cursor_ffi(stream: &Stream, lsn: u64, group_mode: bool) -> Box<Cursor>;

        type ReplayHandle;
        fn start_replay_ffi(
            env: &Env,
            checkpoint: ReplayPosition,
            upper_scn: u64,
            max_pending_bytes: usize,
            max_pending_records: usize,
        ) -> Box<ReplayHandle>;
        fn replay_status_ffi(replay: &ReplayHandle) -> Code;
        fn replay_pause_ffi(replay: &ReplayHandle, paused: bool);
        fn replay_raise_limit_ffi(replay: &ReplayHandle, upper_scn: u64) -> Code;
        fn replay_budget_ffi(replay: &ReplayHandle, memstore_headroom: usize, server_budget: usize);
        fn replay_stop_ffi(replay: &ReplayHandle);
        fn replay_progress_ffi(replay: &ReplayHandle) -> ReplayProgress;
        fn replay_wait_ffi(replay: &ReplayHandle, target_lsn: u64, timeout_us: u64) -> ReplayWait;
        fn replay_seal_ffi(replay: &ReplayHandle, target_lsn: u64) -> ReplayWait;

        type ReplayWork;
        fn replay_work_ffi() -> Box<ReplayWork>;
        // C++ must stop using the borrowed payload before reporting or dropping the task.
        unsafe fn claim<'a>(self: &'a mut ReplayWork, replay: &ReplayHandle) -> ReplayClaim<'a>;
        fn report(self: &mut ReplayWork, outcome: ReplayOutcome, redo_code: i32);

        type Cursor;
        fn reuse_ffi(cursor: &mut Cursor, lsn: u64) -> Code;
        fn next_ffi(cursor: &mut Cursor, replayable_point: u64) -> Code;
        fn bytes(cursor: &Cursor) -> &[u8];
        fn payload(cursor: &Cursor) -> &[u8];
        fn lsn(cursor: &Cursor) -> u64;
        fn end_lsn(cursor: &Cursor) -> u64;
        fn next_lsn(cursor: &Cursor) -> u64;
        fn scn(cursor: &Cursor) -> u64;
        fn log_id(cursor: &Cursor) -> i64;
        fn next_min_scn(cursor: &Cursor) -> u64;
        fn zero_padding_before(cursor: &Cursor) -> u32;
    }
}

pub use ffi::{
    AppendResult, BaseInfo, BaseInfoResult, Code, DiskUsageResult, ImportedGroup, ImportedGroupResult,
    PositionResult, Progress,
};

fn code(result: Result<()>) -> Code {
    match result {
        Ok(()) => Code::Ok,
        Err(error) => error.into(),
    }
}

impl From<Error> for Code {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid => Self::Invalid,
            Error::NotInit => Self::NotInit,
            Error::NotFound => Self::NotFound,
            Error::End => Self::End,
            Error::OutLower => Self::OutLower,
            Error::OutUpper => Self::OutUpper,
            Error::Partial => Self::Partial,
            Error::Duplicate => Self::Duplicate,
            Error::Corrupt => Self::Corrupt,
            Error::UnknownVersion => Self::UnknownVersion,
            Error::Io => Self::Io,
            Error::NoSpace => Self::NoSpace,
            Error::NoMemory => Self::NoMemory,
            Error::Closed => Self::Closed,
            Error::LocalAppendDisabled => Self::LocalAppendDisabled,
            Error::Timeout => Self::Timeout,
            Error::ApplyPending => Self::ApplyPending,
        }
    }
}

impl From<BaseInfo> for stream::BaseInfo {
    fn from(info: BaseInfo) -> Self {
        Self {
            curr_lsn: info.curr_lsn,
            prev_lsn: info.prev_lsn,
            prev_scn: info.prev_scn,
            prev_log_id: info.prev_log_id,
            prev_accumulated_checksum: info.prev_accumulated_checksum,
        }
    }
}

impl From<stream::BaseInfo> for BaseInfo {
    fn from(info: stream::BaseInfo) -> Self {
        Self {
            curr_lsn: info.curr_lsn,
            prev_lsn: info.prev_lsn,
            prev_scn: info.prev_scn,
            prev_log_id: info.prev_log_id,
            prev_accumulated_checksum: info.prev_accumulated_checksum,
        }
    }
}

fn create_env(path: &str, disk_soft_target: u64) -> Box<Env> {
    Box::new(Env::new(path, disk_soft_target))
}

fn start_env_ffi(env: &Env) -> Code {
    code(env.start())
}

fn stop_env_ffi(env: &Env) {
    env.stop();
}

fn create_env_stream_ffi(env: &Env, base: BaseInfo, ref_scn: u64) -> Box<Stream> {
    Box::new(match env.create(base.into(), ref_scn) {
        Ok(stream) => stream,
        Err(error) => Stream::failed(error),
    })
}

fn open_env_stream_ffi(env: &Env) -> Box<Stream> {
    Box::new(match env.open() {
        Ok(stream) => stream,
        Err(error) => Stream::failed(error),
    })
}

fn remove_env_ffi(env: &Env) -> Code {
    code(env.remove())
}

fn disk_usage_env_ffi(env: &Env) -> DiskUsageResult {
    match env.disk_usage() {
        Ok((used, total)) => DiskUsageResult {
            code: Code::Ok,
            used,
            total,
        },
        Err(error) => DiskUsageResult {
            code: error.into(),
            used: 0,
            total: 0,
        },
    }
}

fn update_disk_soft_target_env_ffi(env: &Env, disk_soft_target: u64) {
    env.update_disk_soft_target(disk_soft_target);
}

fn disk_soft_target_env_ffi(env: &Env) -> u64 {
    env.disk_soft_target()
}

fn clone_stream_ffi(stream: &Stream) -> Box<Stream> {
    Box::new(stream.clone())
}

fn status_ffi(stream: &Stream) -> Code {
    match stream.status() {
        Ok(_) => Code::Ok,
        Err(error) => error.into(),
    }
}

fn set_local_append_enabled_ffi(stream: &Stream, enabled: bool) -> Code {
    code(stream.set_local_append_enabled(enabled))
}

fn wait_fenced_local_append_ffi(stream: &Stream, timeout_us: u64) -> Code {
    code(stream.wait_fenced_local_append(std::time::Duration::from_micros(timeout_us)))
}

unsafe fn set_flush_callback_ffi(
    stream: &Stream,
    callbacks: *mut u8,
) -> Code {
    let callbacks = callbacks as usize;
    code(stream.set_flush_callback(move |end_lsn, end_scn| unsafe {
        ffi::publish_flush_ffi(
            callbacks as *mut u8,
            end_lsn,
            end_scn,
        );
    }))
}

fn set_failure_callback_ffi(stream: &Stream) -> Code {
    code(stream.set_failure_callback(|failure| unsafe {
        ffi::report_fatal_ffi(
            failure
                .path
                .as_deref()
                .and_then(std::path::Path::to_str)
                .unwrap_or(""),
            failure.operation,
            failure.raw_os_error.unwrap_or(0),
            failure.code.into(),
        );
    }))
}

fn submit_ffi(stream: &Stream, payload: &[u8], ref_scn: u64) -> AppendResult {
    match stream.submit(payload, ref_scn) {
        Ok(result) => AppendResult {
            code: Code::Ok,
            lsn: result.lsn,
            scn: result.scn,
            end_lsn: result.end_lsn,
            end_scn: result.end_scn,
        },
        Err(error) => AppendResult {
            code: error.into(),
            lsn: 0,
            scn: 0,
            end_lsn: 0,
            end_scn: 0,
        },
    }
}

fn copy_imported_group(
    source_lsn: u64,
    source_scn: u64,
    zero_padding_before: u32,
    bytes: &[u8],
) -> ImportedGroupResult {
    match copied_bytes(bytes) {
        Ok(bytes) => ImportedGroupResult {
            code: Code::Ok,
            group: ImportedGroup {
                source_lsn,
                source_scn,
                zero_padding_before,
                bytes,
            },
        },
        Err(error) => ImportedGroupResult {
            code: error.into(),
            group: ImportedGroup {
                source_lsn: 0,
                source_scn: 0,
                zero_padding_before: 0,
                bytes: Vec::new(),
            },
        },
    }
}

fn append_imported_ffi(stream: &Stream, groups: &[ImportedGroup]) -> AppendResult {
    let result = (|| {
        let mut native = Vec::new();
        native.try_reserve(groups.len()).map_err(|_| Error::NoMemory)?;
        native.extend(groups.iter().map(|group| stream::ImportedGroup {
            source_lsn: group.source_lsn,
            source_scn: group.source_scn,
            zero_padding_before: group.zero_padding_before,
            bytes: &group.bytes,
        }));
        stream.append_imported(&native)
    })();
    match result {
        Ok(result) => AppendResult {
            code: Code::Ok,
            lsn: result.lsn,
            scn: result.scn,
            end_lsn: result.end_lsn,
            end_scn: result.end_scn,
        },
        Err(error) => AppendResult {
            code: error.into(),
            lsn: 0,
            scn: 0,
            end_lsn: 0,
            end_scn: 0,
        },
    }
}

fn apply_progress_ffi(stream: &Stream) -> ffi::ApplyProgress {
    match stream.apply_progress() {
        Ok(progress) => ffi::ApplyProgress {
            code: Code::Ok,
            end_scn: progress.end_scn,
            has_pending: progress.has_pending,
        },
        Err(error) => ffi::ApplyProgress {
            code: error.into(),
            end_scn: 0,
            has_pending: false,
        },
    }
}

fn progress_ffi(stream: &Stream) -> Progress {
    match stream.progress() {
        Ok(progress) => Progress {
            code: Code::Ok,
            begin_scn: progress.begin_scn,
            base_lsn: progress.base_lsn,
            end_lsn: progress.end_lsn,
            end_scn: progress.end_scn,
            ref_scn: progress.ref_scn,
            used_disk: progress.used_disk,
            unrecyclable_disk: progress.unrecyclable_disk,
            integrity: progress.integrity,
        },
        Err(error) => Progress {
            code: error.into(),
            begin_scn: 0,
            base_lsn: 0,
            end_lsn: 0,
            end_scn: 0,
            ref_scn: 0,
            used_disk: 0,
            unrecyclable_disk: 0,
            integrity: false,
        },
    }
}

fn base_info_ffi(stream: &Stream, lsn: u64) -> BaseInfoResult {
    match stream.base_info(block_start(lsn)) {
        Ok(info) => BaseInfoResult {
            code: Code::Ok,
            info: info.into(),
        },
        Err(error) => BaseInfoResult {
            code: error.into(),
            info: BaseInfo {
                curr_lsn: 0,
                prev_lsn: 0,
                prev_scn: 0,
                prev_log_id: 0,
                prev_accumulated_checksum: 0,
            },
        },
    }
}

struct ReadRetentionHandle(Result<stream::ReadRetention>);

fn retain_for_read_ffi(stream: &Stream, lsn: u64) -> Box<ReadRetentionHandle> {
    Box::new(ReadRetentionHandle(stream.retain_for_read(lsn)))
}

fn retain_from_base_ffi(stream: &Stream) -> Box<ReadRetentionHandle> {
    Box::new(ReadRetentionHandle(stream.retain_from_base()))
}

fn read_retention_status_ffi(retention: &ReadRetentionHandle) -> Code {
    match &retention.0 {
        Ok(_) => Code::Ok,
        Err(error) => (*error).into(),
    }
}

fn set_base_lsn_ffi(stream: &Stream, lsn: u64) -> Progress {
    match stream.set_base_lsn(block_start(lsn)) {
        Ok(_) => progress_ffi(stream),
        Err(error) => Progress {
            code: error.into(),
            begin_scn: 0,
            base_lsn: 0,
            end_lsn: 0,
            end_scn: 0,
            ref_scn: 0,
            used_disk: 0,
            unrecyclable_disk: 0,
            integrity: false,
        },
    }
}

fn locate_by_scn_ffi(stream: &Stream, scn: u64) -> PositionResult {
    match stream.locate_by_scn(scn) {
        Ok(lsn) => PositionResult {
            code: Code::Ok,
            lsn,
            scn,
        },
        Err(error) => PositionResult {
            code: error.into(),
            lsn: 0,
            scn: 0,
        },
    }
}

fn locate_by_lsn_ffi(stream: &Stream, lsn: u64) -> PositionResult {
    match stream.locate_by_lsn(lsn) {
        Ok(scn) => PositionResult {
            code: Code::Ok,
            lsn,
            scn,
        },
        Err(error) => PositionResult {
            code: error.into(),
            lsn: 0,
            scn: 0,
        },
    }
}

fn close_ffi(stream: &Stream) -> Code {
    code(stream.close())
}

fn cursor_ffi(stream: &Stream, lsn: u64, group_mode: bool) -> Box<Cursor> {
    Box::new(stream.cursor(lsn, group_mode))
}

fn reuse_ffi(cursor: &mut Cursor, lsn: u64) -> Code {
    code(cursor.reuse(lsn))
}

fn next_ffi(cursor: &mut Cursor, replayable_point: u64) -> Code {
    match cursor.next(replayable_point) {
        Ok(Next::Entry) => Code::Ok,
        Ok(Next::End | Next::BlockedByReplayablePoint) => Code::End,
        Err(error) => error.into(),
    }
}

fn bytes(cursor: &Cursor) -> &[u8] {
    cursor.bytes()
}
fn payload(cursor: &Cursor) -> &[u8] {
    cursor.payload()
}
fn lsn(cursor: &Cursor) -> u64 {
    cursor.lsn()
}
fn end_lsn(cursor: &Cursor) -> u64 {
    cursor.end_lsn()
}
fn next_lsn(cursor: &Cursor) -> u64 {
    cursor.next_lsn()
}
fn scn(cursor: &Cursor) -> u64 {
    cursor.scn()
}
fn log_id(cursor: &Cursor) -> i64 {
    cursor.log_id()
}
fn next_min_scn(cursor: &Cursor) -> u64 {
    cursor.next_min_scn()
}
fn zero_padding_before(cursor: &Cursor) -> u32 {
    cursor.zero_padding_before()
}

pub struct ReplayHandle(Result<Replay>);

impl ReplayHandle {
    fn live(&self) -> &Replay {
        self.0.as_ref().expect("started replay")
    }
}

pub struct ReplayWork(Option<Task>);

impl From<replay::Position> for ffi::ReplayPosition {
    fn from(position: replay::Position) -> Self {
        Self { lsn: position.lsn, scn: position.scn }
    }
}

fn start_replay_ffi(
    env: &Env,
    checkpoint: ffi::ReplayPosition,
    upper_scn: u64,
    max_pending_bytes: usize,
    max_pending_records: usize,
) -> Box<ReplayHandle> {
    Box::new(ReplayHandle(env.open().and_then(|stream| Replay::new(
        &stream,
        replay::Position { lsn: checkpoint.lsn, scn: checkpoint.scn },
        upper_scn,
        Policy {
            max_pending_bytes,
            max_pending_records,
            memory_budget: 0,
            budget_refresh_interval: Some(Duration::from_millis(10)),
        },
    ))))
}

fn replay_status_ffi(replay: &ReplayHandle) -> Code {
    match replay.0.as_ref() {
        Ok(_) => Code::Ok,
        Err(error) => (*error).into(),
    }
}

fn replay_pause_ffi(replay: &ReplayHandle, paused: bool) {
    replay.live().set_paused(paused);
}

fn replay_raise_limit_ffi(replay: &ReplayHandle, upper_scn: u64) -> Code {
    code(replay.live().raise_limit(upper_scn))
}

fn replay_budget_ffi(replay: &ReplayHandle, memstore_headroom: usize, server_budget: usize) {
    // Redo can expand the pending payload in the memstore. Also retain the
    // replay share of the instance memory budget.
    replay.live().set_memory_budget((memstore_headroom / 32).min(server_budget / 100 * 5));
}

fn replay_stop_ffi(replay: &ReplayHandle) {
    replay.live().stop();
}

fn replay_progress_ffi(replay: &ReplayHandle) -> ffi::ReplayProgress {
    let snapshot = replay.live().snapshot();
    ffi::ReplayProgress {
        next_unapplied: snapshot.next_unapplied.into(),
        next_unsubmitted: snapshot.next_unsubmitted.into(),
        max_applied_scn: snapshot.max_applied_scn(),
        pending_records: snapshot.pending_records,
    }
}

fn replay_wait_ffi(replay: &ReplayHandle, target_lsn: u64, timeout_us: u64) -> ffi::ReplayWait {
    let deadline = Instant::now() + Duration::from_micros(timeout_us);
    replay_wait_result(replay.live().wait_through(target_lsn, deadline))
}

fn replay_seal_ffi(replay: &ReplayHandle, target_lsn: u64) -> ffi::ReplayWait {
    replay_wait_result(replay.live().seal_through(target_lsn))
}

fn replay_wait_result(wait: std::result::Result<replay::Snapshot, WaitError>) -> ffi::ReplayWait {
    use ffi::ReplayWaitCode as WaitCode;
    let mut result = ffi::ReplayWait {
        code: WaitCode::Reached,
        wal_code: Code::Ok,
        redo_code: 0,
        position: ffi::ReplayPosition { lsn: 0, scn: 0 },
    };
    result.code = match wait {
        Ok(_) => WaitCode::Reached,
        Err(WaitError::Timeout) => WaitCode::Timeout,
        Err(WaitError::Stopped) => WaitCode::Stopped,
        Err(WaitError::Failed(failure)) => {
            result.position = failure.position.into();
            match failure.kind {
                FailureKind::Wal(error) => {
                    result.wal_code = error.into();
                    WaitCode::WalError
                }
                FailureKind::Redo(code) => {
                    result.redo_code = code;
                    WaitCode::RedoError
                }
                _ => WaitCode::InvalidLog,
            }
        }
    };
    result
}

fn replay_work_ffi() -> Box<ReplayWork> {
    Box::new(ReplayWork(None))
}

impl ReplayWork {
    fn claim(&mut self, replay: &ReplayHandle) -> ffi::ReplayClaim<'_> {
        assert!(self.0.is_none());
        let code = match replay.live().claim() {
            Claim::Work(task) => {
                let task = self.0.insert(task);
                return ffi::ReplayClaim {
                    code: ffi::ReplayClaimCode::Work,
                    position: task.position().into(),
                    log_type: task.log_type(),
                    lane: task.lane(),
                    payload: task.payload(),
                };
            }
            Claim::RefreshBudget => ffi::ReplayClaimCode::RefreshBudget,
            Claim::Done => ffi::ReplayClaimCode::Done,
        };
        ffi::ReplayClaim {
            code,
            position: ffi::ReplayPosition { lsn: 0, scn: 0 },
            log_type: 0,
            lane: 0,
            payload: &[],
        }
    }

    fn report(&mut self, outcome: ffi::ReplayOutcome, redo_code: i32) {
        let outcome = match outcome {
            ffi::ReplayOutcome::Applied => Outcome::Applied,
            ffi::ReplayOutcome::Retry => Outcome::Retry(redo_code),
            ffi::ReplayOutcome::Fatal => Outcome::Fatal(redo_code),
            ffi::ReplayOutcome::Stopped => Outcome::Stopped,
            _ => Outcome::Fatal(redo_code),
        };
        self.0.take().expect("claimed replay work").report(outcome);
    }
}
