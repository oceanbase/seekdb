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
use crate::stream::{AppendResult, BaseInfo, ImportedGroup};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;

const WAIT: Duration = Duration::from_secs(5);

struct Wal {
    stream: Stream,
    directory: PathBuf,
}

impl Wal {
    fn new() -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "wal-replay-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        let stream = Stream::create(
            directory.to_str().unwrap(),
            BaseInfo {
                curr_lsn: 0,
                prev_lsn: 0,
                prev_scn: 0,
                prev_log_id: 0,
                prev_accumulated_checksum: 0,
            },
            0,
        );
        stream.status().unwrap();
        Self { stream, directory }
    }

    fn append(&self, hint: i64, flags: u32, value: u8) -> AppendResult {
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&1i16.to_be_bytes());
        payload.extend_from_slice(&flags.to_be_bytes());
        payload.extend_from_slice(&hint.to_be_bytes());
        payload.push(value);
        self.stream.append(&payload, 0).unwrap()
    }

    fn replay(&self, upper_scn: u64, bytes: usize, records: usize) -> Arc<Replay> {
        Arc::new(
            Replay::new(
                &self.stream,
                Position { lsn: 0, scn: 1 },
                upper_scn,
                Policy {
                    max_pending_bytes: bytes,
                    max_pending_records: records,
                    memory_budget: bytes,
                    budget_refresh_interval: None,
                },
            )
            .unwrap(),
        )
    }
}

impl Drop for Wal {
    fn drop(&mut self) {
        self.stream.close().unwrap();
        fs::remove_dir_all(&self.directory).unwrap();
    }
}

fn request(replay: &Arc<Replay>) -> mpsc::Receiver<Claim> {
    let (send, recv) = mpsc::channel();
    let replay = Arc::clone(replay);
    thread::spawn(move || {
        let _ = send.send(replay.claim());
    });
    recv
}

fn receive(recv: &mpsc::Receiver<Claim>, expected: u8) -> Task {
    let Claim::Work(task) = recv.recv_timeout(WAIT).unwrap() else {
        panic!("expected a redo task");
    };
    assert_eq!(task.payload().last(), Some(&expected));
    task
}

fn claim(replay: &Arc<Replay>, expected: u8) -> Task {
    receive(&request(replay), expected)
}

fn still_blocked(recv: &mpsc::Receiver<Claim>) {
    assert!(matches!(
        recv.recv_timeout(Duration::from_millis(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
}

#[test]
fn same_lane_retry_holds_progress_while_another_lane_finishes() {
    let wal = Wal::new();
    let first = wal.append(8, 0, 1);
    let second = wal.append(40, 0, 2);
    let third = wal.append(3, 0, 3);
    let tail = wal.append(4, 0, 4);
    let replay = wal.replay(MAX_SCN, 1024, 3);

    let old = claim(&replay, 1);
    let old_position = old.position();
    assert_eq!(old.lane(), 8);
    claim(&replay, 3).report(Outcome::Applied);
    old.report(Outcome::Retry(-11));
    let snapshot = replay.snapshot();
    assert_eq!(snapshot.next_unapplied, old_position);
    assert_eq!(snapshot.max_applied_scn(), first.scn - 1);
    assert_eq!(snapshot.next_unsubmitted.lsn, third.end_lsn);
    assert_eq!(snapshot.pending_records, 2);
    assert_eq!(
        replay.wait_through(tail.end_lsn, Instant::now()),
        Err(WaitError::Timeout)
    );

    let retry = claim(&replay, 1);
    assert_eq!(retry.position(), old_position);
    retry.report(Outcome::Applied);
    let same_lane = claim(&replay, 2);
    assert_eq!(same_lane.lane(), 8);
    assert_eq!(same_lane.position().scn, second.scn);
    same_lane.report(Outcome::Applied);
    claim(&replay, 4).report(Outcome::Applied);
    assert_eq!(
        replay
            .wait_through(tail.end_lsn, Instant::now())
            .unwrap()
            .max_applied_scn(),
        tail.scn
    );
}

#[test]
fn pre_barrier_waits_for_predecessors_and_strict_barrier_fences_successors() {
    let wal = Wal::new();
    wal.append(1, 0, 1);
    wal.append(2, PRE_BARRIER, 2);
    wal.append(3, 0, 3);
    wal.append(4, PRE_BARRIER | POST_BARRIER, 4);
    let tail = wal.append(5, 0, 5);
    let replay = wal.replay(MAX_SCN, 1024, 32);

    let predecessor = claim(&replay, 1);
    claim(&replay, 3).report(Outcome::Applied);
    let waiting = request(&replay);
    still_blocked(&waiting);
    predecessor.report(Outcome::Applied);
    receive(&waiting, 2).report(Outcome::Applied);
    let strict = claim(&replay, 4);
    let successor = request(&replay);
    still_blocked(&successor);
    strict.report(Outcome::Applied);
    receive(&successor, 5).report(Outcome::Applied);
    replay.wait_through(tail.end_lsn, Instant::now()).unwrap();
}

#[test]
fn limit_pause_window_and_stop_preserve_leases() {
    let wal = Wal::new();
    let first = wal.append(1, 0, 1);
    let second = wal.append(2, 0, 2);
    let replay = wal.replay(first.scn, 17, 32);

    let first_task = claim(&replay, 1);
    let second_request = request(&replay);
    still_blocked(&second_request);
    assert_eq!(replay.snapshot().pending_bytes, 17);
    assert!(replay.snapshot().next_unsubmitted.lsn < second.end_lsn);

    replay.raise_limit(second.scn).unwrap();
    still_blocked(&second_request);
    assert_eq!(replay.snapshot().pending_bytes, 17);
    assert!(replay.snapshot().next_unsubmitted.lsn < second.end_lsn);

    replay.set_paused(true);
    first_task.report(Outcome::Applied);
    still_blocked(&second_request);
    let snapshot = replay.snapshot();
    assert_eq!(snapshot.pending_records, 0);
    assert!(snapshot.next_unapplied.lsn < second.end_lsn);
    replay.set_paused(false);

    let second_task = receive(&second_request, 2);
    let no_more_work = request(&replay);
    replay.stop();
    assert!(matches!(
        no_more_work.recv_timeout(WAIT).unwrap(),
        Claim::Done
    ));
    assert_eq!(second_task.payload().last(), Some(&2));
    assert_eq!(replay.snapshot().pending_bytes, 17);
    second_task.report(Outcome::Stopped);
    assert_eq!(replay.snapshot().pending_bytes, 0);
    assert_eq!(
        replay.wait_through(second.end_lsn, Instant::now()),
        Err(WaitError::Stopped)
    );
}

#[test]
fn imported_durable_wal_wakes_idle_replay_and_fatal_retains_location() {
    let source = Wal::new();
    let appended = source.append(9, 0, 1);
    let standby = Wal::new();
    let replay = standby.replay(MAX_SCN, 1024, 8);
    let idle = request(&replay);
    still_blocked(&idle);

    let mut cursor = source.stream.cursor(0, true);
    assert_eq!(cursor.next(MAX_SCN).unwrap(), Next::Entry);
    standby
        .stream
        .append_imported(&[ImportedGroup {
            source_lsn: cursor.lsn(),
            source_scn: cursor.scn(),
            zero_padding_before: cursor.zero_padding_before(),
            bytes: cursor.bytes(),
        }])
        .unwrap();

    let task = receive(&idle, 1);
    let position = task.position();
    task.report(Outcome::Fatal(-123));
    assert!(matches!(replay.claim(), Claim::Done));
    let failure = Failure {
        position,
        kind: FailureKind::Redo(-123),
    };
    assert_eq!(replay.snapshot().failure, Some(failure));
    assert_eq!(replay.snapshot().pending_bytes, 0);
    assert_eq!(
        replay.wait_through(appended.end_lsn, Instant::now()),
        Err(WaitError::Failed(failure))
    );
}

#[test]
fn handing_off_requires_the_last_entry_in_a_wal_group() {
    use crate::format::{encode_entry, encode_group};

    let wal = Wal::new();
    let mut payload = [0u8; 17];
    payload[1] = 1;
    payload[3] = 1;
    payload[16] = 1;
    let mut entries = encode_entry(&payload, 10, false).unwrap();
    payload[16] = 2;
    entries.extend(encode_entry(&payload, 11, false).unwrap());
    let group = encode_group(&entries, 0, 11, 1, 0, false).unwrap();
    let target = wal
        .stream
        .append_imported(&[ImportedGroup {
            source_lsn: 0,
            source_scn: 11,
            zero_padding_before: 0,
            bytes: &group,
        }])
        .unwrap()
        .end_lsn;
    let replay = wal.replay(MAX_SCN, 1024, 1);

    claim(&replay, 1).report(Outcome::Applied);
    assert_eq!(replay.seal_through(target), Err(WaitError::Timeout));
    assert_eq!(replay.snapshot().max_applied_scn(), 10);

    claim(&replay, 2).report(Outcome::Applied);
    assert_eq!(replay.seal_through(target).unwrap().max_applied_scn(), 11);
    assert!(matches!(replay.claim(), Claim::Done));
    assert_eq!(replay.seal_through(target).unwrap().max_applied_scn(), 11);
}
