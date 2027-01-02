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

#[test]
fn receipt_order_matches_replay_even_when_producers_finish_out_of_order() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let (tx, rx) = log.ordered_batches();
    let gate = Barrier::new(8);
    thread::scope(|scope| {
        for worker in 0..8_u64 {
            let (log, tx, gate) = (&log, &tx, &gate);
            scope.spawn(move || {
                gate.wait();
                for n in 0..64_u64 {
                    let tag = worker * 64 + n;
                    let records = vec![vec![1; 12], tag.to_be_bytes().to_vec()];
                    log.submit_ordered_batch(records, tag, tx).unwrap();
                    if n % 3 == 0 {
                        thread::yield_now();
                    }
                }
            });
        }
    });
    drop(tx);
    let mut tags = std::collections::BTreeSet::new();
    let mut expected = Vec::new();
    let mut last_end = 0;
    while let Some(receipt) = rx.recv() {
        let wal::BatchEvent::Durable(tag, ticket) = receipt.unwrap() else {
            panic!()
        };
        assert!(tags.insert(tag));
        assert!(ticket.is_complete());
        let (prefix, last) = ticket.wait().unwrap();
        assert_eq!(prefix.len(), 1);
        assert!(prefix[0].position().lsn >= last_end);
        assert!(last.position().lsn >= prefix[0].position().end_lsn);
        last_end = last.position().end_lsn;
        expected.push((last.position().lsn, tag));
        last.mark_applied_with(prefix).unwrap();
    }
    assert_eq!(tags.len(), 512);
    assert_eq!(log.applied_tail().unwrap().curr_lsn, last_end);
    drop(log);
    let log = Stream::open(dir.path()).unwrap();
    let mut scan = log.cursor(0, false);
    for (lsn, tag) in expected {
        assert_eq!(scan.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(scan.payload(), &[1; 12]);
        assert_eq!(scan.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(scan.lsn(), lsn);
        assert_eq!(scan.payload(), tag.to_be_bytes());
    }
    assert_eq!(scan.next(u64::MAX), Ok(Next::End));
}

fn pause_wal_worker(log: &Stream) -> std::sync::mpsc::Sender<()> {
    use std::{
        sync::{mpsc, Mutex},
        time::Duration,
    };
    let (resume, gate) = mpsc::channel();
    let (arrived, wait) = mpsc::channel();
    let once = Mutex::new(Some(gate));
    log.set_flush_callback(move |_, _| {
        if let Some(gate) = once.lock().unwrap().take() {
            arrived.send(()).unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
    })
    .unwrap();
    log.append(b"seed", 0).unwrap();
    wait.recv_timeout(Duration::from_secs(3)).unwrap();
    resume
}

#[test]
fn immediate_positions_cannot_pass_earlier_ordered_batches() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let resume = pause_wal_worker(&log);
    let start = log.applied_tail().unwrap();
    let (tx, rx) = log.ordered_batches();
    log.submit_ordered_batch(vec![vec![1], vec![2]], 10, &tx).unwrap();
    assert!(log.apply_progress().unwrap().has_pending);
    assert_eq!(log.applied_boundary().unwrap(), start);
    assert_eq!(log.applied_tail(), Err(Error::ApplyPending));
    let middle = log.submit_for_apply(b"middle", 100).unwrap();
    log.submit_ordered_batch(vec![vec![3]], 11, &tx).unwrap();
    let more = log.submit_owned_batch_for_apply(vec![vec![4], vec![5]]).unwrap();
    log.submit_ordered_batch(vec![vec![6]], 12, &tx).unwrap();
    tx.wake().unwrap();
    assert!(matches!(rx.recv(), Some(Ok(wal::BatchEvent::Wake))));
    assert!(rx.try_recv().is_none());
    resume.send(()).unwrap();
    let mut got = Vec::new();
    for tag in [10, 11, 12] {
        let wal::BatchEvent::Durable(who, result) = rx.recv().unwrap().unwrap() else {
            panic!()
        };
        assert_eq!(who, tag);
        got.push(result);
    }
    let scns = [
        got[0].position().scn,
        middle.position().scn,
        got[1].position().scn,
        more.position().scn,
        got[2].position().scn,
    ];
    assert!(scns.windows(2).all(|p| p[0] < p[1]));
    assert!(scns[1] >= 100);
    middle.wait().unwrap().mark_applied().unwrap();
    for ticket in got.into_iter().chain([more]) {
        let (prefix, last) = ticket.wait().unwrap();
        last.mark_applied_with(prefix).unwrap();
    }
    assert_eq!(log.applied_tail().unwrap().prev_scn, scns[4]);
}

#[test]
fn fencing_waits_for_unassigned_records_and_rejects_later_requests() {
    use std::time::Duration;
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let resume = pause_wal_worker(&log);
    let (send, recv) = log.ordered_batches();
    for n in 0..64 {
        log.submit_ordered_batch(vec![vec![1], vec![2]], n, &send)
            .unwrap();
    }
    log.set_local_append_enabled(false).unwrap();
    assert_eq!(log.wait_fenced_local_append(Duration::ZERO), Err(Error::Timeout));
    assert_eq!(
        log.submit_ordered_batch(vec![vec![3]], 65, &send),
        Err(Error::LocalAppendDisabled)
    );
    resume.send(()).unwrap();
    log.wait_fenced_local_append(Duration::from_secs(3)).unwrap();
    for n in 0..64 {
        let wal::BatchEvent::Durable(who, ticket) = recv.recv().unwrap().unwrap() else {
            panic!()
        };
        assert_eq!(n, who);
        let (prefix, last) = ticket.wait().unwrap();
        assert_eq!(prefix.len(), 1);
        last.mark_applied_with(prefix).unwrap();
    }
    log.applied_tail().unwrap();
    assert!(recv.try_recv().is_none());
}

#[test]
fn close_drains_accepted_ordered_batches_exactly_once() {
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let (send, recv) = log.ordered_batches();
    for n in 0..128_u64 {
        log.submit_ordered_batch(vec![n.to_be_bytes().to_vec()], n, &send)
            .unwrap();
    }
    log.close().unwrap();
    drop(send);
    let tags: Vec<_> = std::iter::from_fn(|| recv.recv())
        .map(|item| {
            let wal::BatchEvent::Durable(tag, t) = item.unwrap() else {
                panic!()
            };
            assert!(t.is_complete());
            tag
        })
        .collect();
    assert_eq!(tags, (0..128).collect::<Vec<_>>());
    drop(log);
    let recovered = Stream::open(dir.path()).unwrap();
    let mut cursor = recovered.cursor(0, false);
    for n in 0..128_u64 {
        assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(cursor.payload(), n.to_be_bytes());
    }
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
}

#[test]
fn rejected_registration_cannot_shift_the_next_receipt() {
    let dir = tempdir().unwrap();
    let other_dir = tempdir().unwrap();
    let log = create(dir.path());
    let other = create(other_dir.path());
    let (tx, rx) = log.ordered_batches();
    let before = log.applied_tail().unwrap();
    assert_eq!(
        other.submit_ordered_batch(vec![vec![1]], 1, &tx),
        Err(Error::Invalid)
    );
    assert_eq!(log.submit_ordered_batch(vec![], 2, &tx), Err(Error::Invalid));
    let (dead, dropped) = log.ordered_batches();
    drop(dropped);
    assert_eq!(log.submit_ordered_batch(vec![vec![3]], 3, &dead), Err(Error::Io));
    assert_eq!(log.applied_tail().unwrap(), before);
    log.submit_ordered_batch(vec![vec![4]], 4, &tx).unwrap();
    let wal::BatchEvent::Durable(id, receipt) = rx.recv().unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(id, 4);
    let (prefix, last) = receipt.wait().unwrap();
    last.mark_applied_with(prefix).unwrap();
    assert!(log.applied_tail().unwrap().prev_scn > before.prev_scn);
    assert!(rx.try_recv().is_none());
}

#[test]
fn blocked_submissions_observe_fencing_and_shutdown() {
    use std::{sync::mpsc, time::Duration};
    for close in [false, true] {
        let dir = tempdir().unwrap();
        let log = create(dir.path());
        let resume = pause_wal_worker(&log);
        for _ in 0..wal::MAX_APPEND_BATCH_REQUESTS {
            log.submit(b"accepted", 0).unwrap();
        }
        let gate = &Barrier::new(9);
        thread::scope(|scope| {
            let (send, recv) = mpsc::channel();

            for _ in 0..8 {
                let (send, log) = (send.clone(), &log);
                scope.spawn(move || {
                    gate.wait();
                    send.send(log.submit(b"unaccepted", 0)).unwrap();
                });
            }
            gate.wait();
            assert!(matches!(
                recv.recv_timeout(Duration::from_millis(80)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let expected = if close {
                scope.spawn(|| log.close().unwrap());
                Error::Closed
            } else {
                log.set_local_append_enabled(false).unwrap();
                Error::LocalAppendDisabled
            };
            for _ in 0..8 {
                assert_eq!(recv.recv_timeout(Duration::from_secs(3)).unwrap(), Err(expected));
            }
            resume.send(()).unwrap();
        });
        if !close {
            log.set_local_append_enabled(true).unwrap();
            log.append(b"after", 0).unwrap();
        }
        drop(log);
        let reopened = Stream::open(dir.path()).unwrap();
        let mut scan = reopened.cursor(0, false);
        for expected in [b"seed".as_slice()]
            .into_iter()
            .chain(std::iter::repeat_n(
                b"accepted".as_slice(),
                wal::MAX_APPEND_BATCH_REQUESTS,
            ))
            .chain((!close).then_some(b"after".as_slice()))
        {
            assert_eq!(scan.next(u64::MAX), Ok(Next::Entry));
            assert_eq!(scan.payload(), expected);
        }
        assert_eq!(scan.next(u64::MAX), Ok(Next::End));
    }
}

#[test]
fn rejected_head_releases_capacity_without_another_append() {
    use std::{sync::mpsc, time::Duration};
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let resume = pause_wal_worker(&log);
    for _ in 0..wal::MAX_APPEND_BATCH_REQUESTS {
        log.submit(b"fill", 0).unwrap();
    }
    let (dead, receiver) = log.ordered_batches();
    drop(receiver);
    let (send, recv) = mpsc::channel();
    let first = log.clone();
    let first = thread::spawn(move || {
        let records = vec![vec![0]; wal::MAX_APPEND_BATCH_REQUESTS];
        send.send(first.submit_ordered_batch(records, 1, &dead)).unwrap();
    });
    assert!(matches!(
        recv.recv_timeout(Duration::from_millis(60)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let (send, done) = mpsc::channel();
    let other = log.clone();
    let next = thread::spawn(move || send.send(other.append(b"next", 0)).unwrap());
    assert!(matches!(
        done.recv_timeout(Duration::from_millis(60)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    resume.send(()).unwrap();
    assert_eq!(recv.recv_timeout(Duration::from_secs(3)).unwrap(), Err(Error::Io));
    done.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
    first.join().unwrap();
    next.join().unwrap();
    log.applied_tail().unwrap();
}

#[test]
fn mixed_size_batches_resume_and_replay_exactly_once() {
    use std::{sync::mpsc, time::Duration};
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let resume = pause_wal_worker(&log);
    let (send, done) = mpsc::channel();
    let mut workers = Vec::new();
    for tag in 0..16u8 {
        let (log, send) = (log.clone(), send.clone());
        workers.push(thread::spawn(move || {
            let (count, len) = match tag % 3 {
                0 => (3, 512 * 1024),
                1 => (wal::MAX_APPEND_BATCH_REQUESTS, 32),
                _ => (1, 96_000),
            };
            let batch = log
                .submit_owned_batch_for_apply(vec![vec![tag; len]; count])
                .unwrap();
            let (prefix, tail) = batch.wait().unwrap();
            let mut positions = prefix.iter().map(|r| r.position().lsn).collect::<Vec<_>>();
            positions.push(tail.position().lsn);
            assert_eq!(positions.len(), count);
            tail.mark_applied_with(prefix).unwrap();
            send.send((positions, tag, len)).unwrap();
        }));
    }
    thread::sleep(Duration::from_millis(60));
    resume.send(()).unwrap();
    let mut expected = Vec::new();
    for _ in 0..16 {
        let (positions, tag, len) = done.recv_timeout(Duration::from_secs(5)).unwrap();
        expected.extend(positions.into_iter().map(|lsn| (lsn, tag, len)));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    log.applied_tail().unwrap();
    drop(log);
    let log = Stream::open(dir.path()).unwrap();
    let mut scan = log.cursor(0, false);
    assert_eq!(scan.next(u64::MAX), Ok(Next::Entry));
    assert_eq!(scan.payload(), b"seed");
    expected.sort_unstable();
    for (lsn, tag, len) in expected {
        assert_eq!(scan.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(scan.lsn(), lsn);
        assert_eq!(scan.payload().len(), len);
        assert!(scan.payload().iter().all(|&byte| byte == tag));
    }
    assert_eq!(scan.next(u64::MAX), Ok(Next::End));
}

#[test]
fn a_waiting_full_batch_cannot_be_bypassed_by_smaller_writes() {
    use std::{sync::mpsc, time::Duration};
    let dir = tempdir().unwrap();
    let log = create(dir.path());
    let resume = pause_wal_worker(&log);
    log.submit(b"prior", 0).unwrap();

    let (send, done) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let batch = vec![vec![1]; wal::MAX_APPEND_BATCH_REQUESTS];
            let receipt = log.submit_owned_batch_for_apply(batch).unwrap();
            let (head, tail) = receipt.wait().unwrap();
            let last = tail.position().lsn;
            tail.mark_applied_with(head).unwrap();
            send.send(last).unwrap();
        });
        assert!(matches!(
            done.recv_timeout(Duration::from_millis(80)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let (tx, rx) = mpsc::channel();
        let stream = &log;
        scope.spawn(move || {
            tx.send(stream.submit(b"later", 0).unwrap().lsn).unwrap();
        });
        let early = rx.recv_timeout(Duration::from_millis(80));
        resume.send(()).unwrap();
        assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
        let last = done.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap() > last);
    });
}

#[test]
fn a_single_record_above_the_batch_limit_replays_before_following_requests() {
    let dir = tempdir().unwrap();
    let log = Stream::create(dir.path(), BaseInfo::ORIGIN, 0).unwrap();
    let large = vec![42; wal::MAX_APPEND_BATCH_BYTES + 1];
    let first = log.submit_durable(&large, 1).unwrap();
    let next = log.submit_durable(b"following", 2).unwrap();
    let next = next.wait().unwrap();
    let first = first.wait().unwrap();
    assert!(first.lsn < next.lsn);
    drop(log);

    let log = Stream::open(dir.path()).unwrap();
    let mut cursor = log.cursor(0, false);
    for (lsn, payload) in [(first.lsn, large.as_slice()), (next.lsn, b"following")] {
        assert_eq!(cursor.next(u64::MAX), Ok(Next::Entry));
        assert_eq!(cursor.lsn(), lsn);
        assert_eq!(cursor.payload(), payload);
    }
    assert_eq!(cursor.next(u64::MAX), Ok(Next::End));
}
