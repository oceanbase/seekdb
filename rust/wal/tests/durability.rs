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

use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    sync::Barrier,
    thread,
};
use tempfile::tempdir;
use wal::{BaseInfo, Error, Next, SegmentSize, Stream};

fn create(path: &std::path::Path) -> Stream {
    Stream::create_with_segment_size(path, BaseInfo::ORIGIN, 0, SegmentSize::Small).unwrap()
}

#[test]
fn concurrent_appends_replay_once_in_acknowledged_log_order() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let start = Barrier::new(4);
    let mut expected = thread::scope(|scope| {
        let mut workers = Vec::new();
        for writer in 0..4 {
            let (log, start) = (&log, &start);
            workers.push(scope.spawn(move || {
                start.wait();
                (0..32)
                    .map(|n| {
                        let payload = format!("{writer}/{n}");
                        let record = log.append(payload.as_bytes(), n + 1).unwrap();
                        (record.lsn, payload)
                    })
                    .collect::<Vec<_>>()
            }));
        }
        workers
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    drop(log);
    expected.sort_unstable();
    let log = Stream::open(dir.path()).unwrap();
    let mut cursor = log.cursor(0, false);
    for (lsn, bytes) in expected {
        assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(cursor.lsn(), lsn);
        assert_eq!(cursor.payload(), bytes.as_bytes());
    }
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
}

#[test]
fn capacity_rejection_does_not_break_subsequent_appends_or_recycling() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let limit = log.max_log_body_size();
    assert_eq!(log.append(&vec![1; limit + 1], 1), Err(Error::Invalid));
    let large = vec![42; limit];
    let first = log.append(&large, 2).unwrap();
    let second = log.append(b"after boundary", 3).unwrap();
    drop(log);
    let log = Stream::open(dir.path()).unwrap();
    let pin = log.retain_for_read(first.lsn).unwrap();
    let other = log.retain_for_read(first.lsn).unwrap();
    drop(pin);
    assert!(log.set_base_lsn(first.end_lsn).unwrap().base_lsn <= first.lsn);
    let mut read = log.cursor(0, false);
    assert_eq!(read.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(read.payload(), large);
    drop(read);
    drop(other);
    assert_eq!(
        log.set_base_lsn(first.end_lsn).unwrap().base_lsn,
        first.end_lsn
    );
    drop(log);
    let log = Stream::open(dir.path()).unwrap();
    assert!(matches!(
        log.retain_for_read(first.lsn),
        Err(Error::OutLower)
    ));
    let mut read = log.cursor(second.lsn, false);
    assert_eq!(read.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(read.payload(), b"after boundary");
    assert_eq!(read.next(u64::MAX), Ok(Next::End));
}

#[test]
fn close_drains_outstanding_submissions() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    for i in 1..=128u64 {
        log.submit(&i.to_be_bytes(), i).unwrap();
    }
    log.close().unwrap();
    drop(log);
    let log = Stream::open(dir.path()).unwrap();
    let mut read = log.cursor(0, false);
    for i in 1..=128u64 {
        assert_eq!(read.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(read.payload(), i.to_be_bytes());
    }
    assert_eq!(read.next(u64::MAX), Ok(Next::End));
}

// Locate the injected record by its unique payload, independent of WAL header sizes.
#[test]
fn recovery_discards_an_incomplete_tail_but_rejects_corrupt_durable_data() {
    const MARKER: &[u8] = b"confirmed record before a torn write";
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let record = log.append(MARKER, 1).unwrap();
    drop(log);
    let (path, offset) = fs::read_dir(dir.path())
        .unwrap()
        .find_map(|entry| {
            let path = entry.unwrap().path();
            if !path.is_file() {
                return None;
            }
            let bytes = fs::read(&path).unwrap();
            let pos = bytes.windows(MARKER.len()).position(|b| b == MARKER)?;
            Some((path, pos))
        })
        .unwrap();
    let overwrite = |offset: usize, data: &[u8]| {
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(data).unwrap();
        file.sync_all().unwrap();
    };
    overwrite(offset + MARKER.len(), b"torn");
    {
        let log = Stream::open(dir.path()).unwrap();
        let mut cursor = log.cursor(0, false);
        assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(cursor.payload(), MARKER);
        assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
        assert_eq!(log.progress().unwrap().end_lsn, record.end_lsn);
        log.append(b"next confirmed", 2).unwrap();
    }
    overwrite(offset, b"X");
    assert!(matches!(Stream::open(dir.path()), Err(Error::Corrupt)));
}

#[test]
fn owned_batch_crossing_segments_replays_original_payloads_at_acknowledged_positions() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let payloads = vec![vec![0x4a; 700_001], vec![0x97; 400_003], vec![0xe5; 17]];
    let batch = log.submit_owned_batch_for_apply(payloads.clone()).unwrap();
    let (preceding, last) = batch.wait().unwrap();
    let positions: Vec<_> = preceding.iter().chain([&last]).map(|r| r.position()).collect();
    assert_eq!(positions.len(), payloads.len());
    last.mark_applied_with(preceding).unwrap();
    drop(log);

    let log = Stream::open(dir.path()).unwrap();
    let mut cursor = log.cursor(0, false);
    for (position, payload) in positions.iter().zip(payloads) {
        assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(cursor.lsn(), position.lsn);
        assert_eq!(cursor.payload(), payload);
    }
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
}

#[test]
fn recovery_preserves_the_prefix_when_a_multi_page_append_stops_mid_record() {
    let source = tempdir().unwrap();
    let log = create(source.path());
    let confirmed = log.append(b"confirmed", 1).unwrap();
    log.append(&vec![0x51; 128 * 1024], 2).unwrap();
    let mut groups = log.groups(confirmed.end_lsn);
    let record = groups.read().unwrap().unwrap();
    let bytes = record.group.bytes;

    for (reopen, same_history) in [(false, true), (true, true), (true, false)] {
        let dir = tempdir().unwrap();
        let target = create(dir.path());
        // Same length and next log ID, but only one predecessor checksum matches.
        let first = if same_history { b"confirmed" } else { b"different" };
        assert_eq!(target.append(first, 1).unwrap(), confirmed);
        drop(target);
        if reopen {
            drop(Stream::open(dir.path()).unwrap());
        }

        // Only the first pages of the next append reached the existing
        // segment. Leave its original allocation and unwritten suffix intact.
        let path = dir.path().join("0000000000000000.log");
        let start = 4096 + confirmed.end_lsn;
        let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start(start)).unwrap();
        file.write_all(&bytes[..12288 - start as usize]).unwrap();
        file.sync_all().unwrap();
        drop(file);

        if !same_history {
            assert!(matches!(Stream::open(dir.path()), Err(Error::Corrupt)));
            continue;
        }
        let target = Stream::open(dir.path()).unwrap();
        assert_eq!(target.progress().unwrap().end_lsn, confirmed.end_lsn);
        target.append(b"replacement", 2).unwrap();
        drop(target);

        let target = Stream::open(dir.path()).unwrap();
        let mut cursor = target.cursor(0, false);
        for expected in [b"confirmed".as_slice(), b"replacement"] {
            assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
            assert_eq!(cursor.payload(), expected);
        }
        assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
    }
}

#[test]
fn recovery_rejects_a_zeroed_suffix_of_a_complete_last_record() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    log.append(b"confirmed", 1).unwrap();
    log.append(&vec![0x51; 128 * 1024], 2).unwrap();
    drop(log);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("0000000000000000.log"))
        .unwrap();
    file.seek(SeekFrom::Start(12288)).unwrap();
    let remaining = file.metadata().unwrap().len() - 12288;
    file.write_all(&vec![0; remaining as usize]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(matches!(Stream::open(dir.path()), Err(Error::Corrupt)));
}
