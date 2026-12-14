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

//! Exercise segment geometry through the WAL's public persistence and replay API.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::format::{segment_path, ENTRY_HEADER_SIZE, GROUP_HEADER_SIZE, SEGMENT_HEADER_SIZE};
use crate::{BaseInfo, Error, ImportedGroup, Next, SegmentSize, Stream, MAX_LOG_BODY_SIZE};

const SMALL_FILE_BYTES: u64 = 1024 * 1024;
const SMALL_CAPACITY: u64 = SMALL_FILE_BYTES - SEGMENT_HEADER_SIZE;

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wal-segment-size-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn small(&self) -> Stream {
        Stream::create_with_segment_size(&self.0, BaseInfo::ORIGIN, 0, SegmentSize::Small).unwrap()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn small_stream_fits_exactly_one_segment_and_rejects_oversize_before_reserving() {
    let dir = Directory::new();
    let wal = dir.small();
    let limit = wal.max_log_body_size();
    assert_eq!(
        limit + GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE,
        SMALL_CAPACITY as usize
    );

    let large = vec![42; limit + 1];
    assert_eq!(wal.append(&large, 10), Err(Error::Invalid));
    assert!(matches!(
        wal.submit_owned_batch_for_apply(vec![b"prefix".to_vec(), large]),
        Err(Error::Invalid)
    ));
    assert_eq!(wal.progress().unwrap().end_lsn, 0);
    assert!(!segment_path(&dir.0, 0).exists());

    let exact = vec![43; limit];
    let first = wal.append(&exact, 10).unwrap();
    assert_eq!(first.end_lsn, SMALL_CAPACITY);
    assert_eq!(
        fs::metadata(segment_path(&dir.0, 0)).unwrap().len(),
        SMALL_FILE_BYTES
    );
    drop(wal);

    let reopened = Stream::open(&dir.0).unwrap();
    assert_eq!(reopened.segment_size(), SegmentSize::Small);
    assert_eq!(reopened.max_log_body_size(), limit);
    let second = reopened.append(b"after boundary", 20).unwrap();
    assert_eq!(second.lsn, SMALL_CAPACITY + GROUP_HEADER_SIZE as u64);
    assert!(segment_path(&dir.0, 1).is_file());
    let mut cursor = reopened.cursor(0, false);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(cursor.payload(), exact);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(cursor.payload(), b"after boundary");
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));

    let other = Directory::new();
    let standard = Stream::create(&other.0, BaseInfo::ORIGIN, 0).unwrap();
    assert_eq!(standard.segment_size(), SegmentSize::Standard);
    assert_eq!(standard.max_log_body_size(), MAX_LOG_BODY_SIZE);
    standard.append(&vec![44; limit + 1], 10).unwrap();
}

#[test]
fn short_padding_is_preserved_by_small_stream_import_and_reopen() {
    let source_dir = Directory::new();
    let source = source_dir.small();
    let fill = vec![7; source.max_log_body_size() - 32];
    let first = source.append(&fill, 10).unwrap();
    assert_eq!(first.end_lsn, SMALL_CAPACITY - 32);
    let end = source.append(b"next", 11).unwrap();

    let target_dir = Directory::new();
    let target = target_dir.small();
    let mut groups = source.cursor(0, true);
    for expected_padding in [0, 32] {
        assert_eq!(groups.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(groups.zero_padding_before(), expected_padding);
        target
            .append_imported(&[ImportedGroup {
                source_lsn: groups.lsn(),
                source_scn: groups.scn(),
                bytes: groups.bytes(),
                zero_padding_before: expected_padding,
            }])
            .unwrap();
    }
    assert_eq!(target.progress().unwrap().end_lsn, end.end_lsn);
    drop(target);

    let reopened = Stream::open(&target_dir.0).unwrap();
    let mut cursor = reopened.cursor(first.end_lsn, true);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(cursor.lsn(), SMALL_CAPACITY);
    assert_eq!(cursor.zero_padding_before(), 32);
    let mut entries = reopened.cursor(0, false);
    assert_eq!(entries.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(entries.payload(), fill);
    assert_eq!(entries.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(entries.payload(), b"next");
    assert_eq!(entries.next(u64::MAX), Ok(Next::End));
}

#[test]
fn applied_prefix_stops_before_both_kinds_of_segment_padding() {
    for remaining in [32, 640] {
        let dir = Directory::new();
        let wal = dir.small();
        let first = vec![5; wal.max_log_body_size() - remaining];
        let batch = wal.submit_owned_batch_for_apply(vec![first, vec![6; 1024]]).unwrap();
        let (mut earlier, pending) = batch.wait().unwrap();
        let first = earlier.pop().unwrap();
        let before = wal.base_info(first.position().end_lsn).unwrap();
        assert_eq!(before.curr_lsn, SMALL_CAPACITY - remaining as u64);
        first.mark_applied().unwrap();
        assert_eq!(wal.applied_boundary(), Ok(before));
        assert!(matches!(wal.set_base_lsn(SMALL_CAPACITY), Err(Error::ApplyPending)));
        assert_eq!(wal.checkpoint_recycle_boundary().unwrap().advance(), Ok(0));
        pending.mark_applied().unwrap();
        assert_eq!(wal.applied_boundary(), wal.applied_tail());
        assert_eq!(wal.checkpoint_recycle_boundary().unwrap().advance(), Ok(SMALL_CAPACITY));
    }
}

#[test]
fn reserved_appends_do_not_advance_the_durable_prefix() {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    let dir = Directory::new();
    let wal = dir.small();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    // Hold the WAL worker after the first write while reserving two more.
    wal.set_flush_callback(move |_, scn| {
        if scn == 10 {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
    }).unwrap();
    wal.append(b"first", 10).unwrap();
    let before = wal.applied_tail().unwrap();
    let middle = wal.submit_durable(b"untracked", 20).unwrap();
    let pending = wal.submit_for_apply(b"tracked", 30).unwrap();
    assert_eq!(wal.applied_boundary(), Ok(before));
    assert_eq!(wal.applied_tail(), Err(Error::ApplyPending));
    release.send(()).unwrap();
    let end = middle.wait().unwrap().end_lsn;
    let pending = pending.wait().unwrap();
    assert_eq!(wal.applied_boundary(), wal.base_info(end));
    pending.mark_applied().unwrap();
    assert_eq!(wal.applied_boundary().unwrap().prev_scn, 30);
}

#[test]
fn small_checkpoint_recycles_only_applied_unpinned_segments_and_survives_reopen() {
    let dir = Directory::new();
    let wal = dir.small();
    // Force a padding group ahead of the second segment while the preceding
    // record has been written but has not finished applying.
    let pending = wal
        .submit_for_apply(&vec![5; wal.max_log_body_size() - 640], 1)
        .unwrap()
        .wait()
        .unwrap();
    let second = wal.append(&vec![6; 1024], 2).unwrap();
    assert_eq!(second.lsn, SMALL_CAPACITY + GROUP_HEADER_SIZE as u64);
    assert_eq!(wal.checkpoint_recycle_boundary().unwrap().advance(), Ok(0));
    pending.mark_applied().unwrap();
    let retained = wal.retain_from_base().unwrap();
    assert_eq!(wal.checkpoint_recycle_boundary().unwrap().advance(), Ok(0));
    drop(retained);
    let expected_base = wal.base_info(SMALL_CAPACITY).unwrap();
    assert_eq!(
        wal.checkpoint_recycle_boundary().unwrap().advance(),
        Ok(SMALL_CAPACITY)
    );
    assert!(!segment_path(&dir.0, 0).exists());
    assert!(segment_path(&dir.0, 1).is_file());
    drop(wal);

    let reopened = Stream::open(&dir.0).unwrap();
    assert_eq!(reopened.segment_size(), SegmentSize::Small);
    assert_eq!(reopened.progress().unwrap().base_lsn, SMALL_CAPACITY);
    assert_eq!(reopened.base_info(SMALL_CAPACITY), Ok(expected_base));
    assert!(matches!(reopened.retain_for_read(0), Err(Error::OutLower)));
    let mut cursor = reopened.cursor(SMALL_CAPACITY, false);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(cursor.payload(), vec![6; 1024]);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
}

#[test]
fn import_rejects_a_group_too_large_for_the_destination() {
    let dir = Directory::new();
    let small = dir.small();
    let other = Directory::new();
    let standard = Stream::create(&other.0, BaseInfo::ORIGIN, 0).unwrap();
    standard
        .append(&vec![7; small.max_log_body_size() + 1], 10)
        .unwrap();
    let mut cursor = standard.cursor(0, true);
    assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
    assert!(small
        .append_imported(&[ImportedGroup {
            source_lsn: 0,
            source_scn: 10,
            bytes: cursor.bytes(),
            zero_padding_before: 0,
        }])
        .is_err());
    assert_eq!(small.progress().unwrap().end_lsn, 0);
    small.append(b"valid after rejected import", 10).unwrap();
}

#[test]
fn recovery_checks_publications_and_replays_only_the_captured_tail() {
    use crate::RecoveryLog;

    for size in [SegmentSize::Standard, SegmentSize::Small] {
        let directory = Directory::new();
        let base = BaseInfo {
            curr_lsn: size.data_bytes(),
            prev_scn: 10,
            ..BaseInfo::ORIGIN
        };
        let stream = Stream::create_with_segment_size(&directory.0, base, 10, size).unwrap();
        let first = stream.append(b"first", 20).unwrap();
        let second = stream.append(b"second", 30).unwrap();
        let log = RecoveryLog::open(&stream).unwrap();
        let third = stream.append(b"later", 40).unwrap();

        let valid = [
            (second.end_lsn, 30, "captured tail"),
            (first.end_lsn, 20, "first"),
            (base.curr_lsn - 1, 9, "recycled"),
            (base.curr_lsn, 10, "base"),
            (first.end_lsn, 20, "duplicate"),
        ];
        assert_eq!(log.mismatched_publication(valid), Ok(None));
        for (lsn, scn) in [
            (base.curr_lsn - 1, 11),
            (base.curr_lsn, 9),
            (first.end_lsn - 1, 20),
            (first.end_lsn, 19),
            (first.end_lsn, 21),
            (second.end_lsn, 31),
            (third.end_lsn, 30),
            (third.end_lsn, 40),
        ] {
            let batch = valid.into_iter().chain([(lsn, scn, "bad")]);
            assert_eq!(log.mismatched_publication(batch), Ok(Some("bad")));
        }

        let mut records = Vec::new();
        let end = log.replay_from(first.end_lsn, |entry| {
            records.push((entry.scn, entry.payload.to_vec()));
            Ok::<(), Error>(())
        }).unwrap();
        assert_eq!(end, second.end_lsn);
        assert_eq!(records, [(30, b"second".to_vec())]);
        assert_eq!(log.replay_from(base.curr_lsn - 1, |_| Ok(())), Err(Error::OutLower));
        assert_eq!(log.replay_from(third.end_lsn, |_| Ok(())), Err(Error::OutUpper));
    }
}

#[test]
fn recovery_checks_out_of_order_publications_across_segments_and_padding() {
    let directory = Directory::new();
    let stream = directory.small();
    let first = stream.append(b"first", 10).unwrap();
    let fill = vec![7; stream.max_log_body_size() - first.end_lsn as usize - 32];
    let second = stream.append(&fill, 20).unwrap();
    assert_eq!(second.end_lsn, SMALL_CAPACITY - 32);
    let third = stream.append(b"next segment", 30).unwrap();
    let fourth = stream.append(b"fourth", 40).unwrap();
    stream.append(b"tail", 50).unwrap();
    let log = crate::RecoveryLog::open(&stream).unwrap();
    let valid = [
        (fourth.end_lsn, 40, 4),
        (second.end_lsn, 20, 2),
        (first.end_lsn, 10, 1),
        (SMALL_CAPACITY, 20, 0),
        (third.end_lsn, 30, 3),
    ];
    assert_eq!(log.mismatched_publication(valid), Ok(None));
    for (lsn, scn) in [
        (second.end_lsn + 1, 20),
        (third.end_lsn - 1, 30),
        (fourth.end_lsn, 30),
    ] {
        let batch = valid.into_iter().chain([(lsn, scn, 5)]);
        assert_eq!(log.mismatched_publication(batch), Ok(Some(5)));
    }
}

#[test]
fn recovery_propagates_bad_wal_bytes_and_short_reads_before_the_tail() {
    use std::io::{Seek, SeekFrom, Write};
    use crate::RecoveryLog;

    for size in [SegmentSize::Standard, SegmentSize::Small] {
        let directory = Directory::new();
        let stream = Stream::create_with_segment_size(&directory.0, BaseInfo::ORIGIN, 0, size).unwrap();
        let first = stream.append(b"first", 10).unwrap();
        stream.append(b"second", 20).unwrap();
        let log = RecoveryLog::open(&stream).unwrap();
        let mut file = fs::OpenOptions::new().write(true).open(segment_path(&directory.0, 0)).unwrap();
        let offset = SEGMENT_HEADER_SIZE + (GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE) as u64;
        let batch = [(first.end_lsn, 10, ())];
        // As in a single replay-boundary lookup, validate the group at the boundary.
        file.seek(SeekFrom::Start(first.end_lsn + offset)).unwrap();
        file.write_all(b"X").unwrap();
        assert_eq!(log.mismatched_publication(batch), Err(Error::Corrupt));
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(b"X").unwrap();
        assert_eq!(log.mismatched_publication(batch), Err(Error::Corrupt));
        assert_eq!(log.replay_from(0, |_| Ok(())), Err(Error::Corrupt));
        file.set_len(offset).unwrap();
        assert!(log.mismatched_publication(batch).is_err());
        assert!(log.replay_from(0, |_| Ok::<(), Error>(())).is_err());
    }
}
