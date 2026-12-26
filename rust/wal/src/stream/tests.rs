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

use super::{BaseInfo, Error, ImportedGroup, Next, SegmentSize, Stream};
use crate::format::{
    encode_entry, encode_group, segment_path, ENTRY_HEADER_SIZE, GROUP_HEADER_SIZE,
    SEGMENT_HEADER_SIZE,
};
use std::fs::OpenOptions;
use std::path::Path;
use tempfile::tempdir;

fn import(path: &Path, payloads: &[&[u8]]) -> Vec<u8> {
    let log =
        Stream::create_with_segment_size(path, BaseInfo::ORIGIN, 0, SegmentSize::Small).unwrap();
    let mut entries = Vec::new();
    for (i, payload) in payloads.iter().enumerate() {
        entries.extend(encode_entry(payload, i as u64 + 1, false).unwrap());
    }
    let source_scn = payloads.len() as u64;
    let bytes = encode_group(&entries, 0, source_scn, 1, 0, false).unwrap();
    log.append_imported(&[ImportedGroup {
        source_lsn: 0,
        source_scn,
        zero_padding_before: 0,
        bytes: &bytes,
    }])
    .unwrap();
    bytes
}

#[test]
fn imported_entries_resume_at_the_exact_replay_and_seek_positions() {
    let dir = tempdir().unwrap();
    let bytes = import(dir.path(), &[b"alpha", b"beta", b"gamma"]);
    let log = Stream::open(dir.path()).unwrap();
    let tail = log.append(b"tail", 4).unwrap();

    let mut cursor = log.cursor(0, false);
    for (limit, expected) in [(1, b"alpha".as_slice()), (2, b"beta".as_slice())] {
        assert_eq!(cursor.next(limit - 1), Ok(Next::BlockedByReplayablePoint));
        assert_eq!(cursor.next_min_scn(), limit);
        assert_eq!(cursor.next(limit), Ok(Next::Entry));
        assert_eq!(cursor.next_min_scn(), 0);
        assert_eq!(cursor.payload(), expected);
        assert_eq!(cursor.scn(), limit);
        assert_eq!(cursor.next_lsn(), bytes.len() as u64);
    }
    let second = cursor.entry_position().unwrap();
    assert_eq!(cursor.next(2), Ok(Next::BlockedByReplayablePoint));
    assert_eq!(cursor.entry_position(), Some(second));
    assert_eq!(cursor.payload(), b"beta");
    cursor.reuse(cursor.lsn() + 1).unwrap();
    assert_eq!(cursor.entry_position(), None);
    assert_eq!(cursor.next(3), Err(Error::Partial));
    cursor.seek_entry(second).unwrap();
    assert_eq!(cursor.entry_position(), Some(second));
    assert_eq!(cursor.payload(), b"beta");
    assert_eq!(cursor.next(3), Ok(Next::Entry));
    assert_eq!(cursor.payload(), b"gamma");
    assert_eq!(cursor.end_lsn(), bytes.len() as u64);
    assert_eq!(cursor.next(4), Ok(Next::Entry));
    assert_eq!(cursor.lsn(), tail.lsn);
    assert_eq!(cursor.payload(), b"tail");
    assert_eq!(cursor.next(4), Ok(Next::End));

    let mut groups = log.cursor(0, true);
    assert_eq!(groups.seek_entry(second), Err(Error::Invalid));
    assert_eq!(groups.next(0), Ok(Next::Entry));
    assert_eq!(groups.bytes(), bytes);
    assert_eq!(groups.scn(), 3);
    assert_eq!(groups.log_id(), 1);
    assert_eq!(groups.next(0), Ok(Next::Entry));
    assert_eq!(groups.log_id(), 2);
    assert_eq!(groups.end_lsn(), tail.end_lsn);
}

#[test]
fn corrupt_last_entry_rejects_the_group_before_exposing_any_entry() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempdir().unwrap();
    let bytes = import(dir.path(), &[b"alpha", b"beta", b"gamma"]);
    let log = Stream::open(dir.path()).unwrap();
    let mut cursor = log.cursor(0, false);
    assert_eq!(cursor.next(1), Ok(Next::Entry));
    let first = cursor.entry_position().unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .open(segment_path(dir.path(), 0))
        .unwrap();
    file.seek(SeekFrom::Start(
        SEGMENT_HEADER_SIZE + bytes.len() as u64 - 1,
    ))
    .unwrap();
    file.write_all(b"X").unwrap();
    file.sync_all().unwrap();
    assert_eq!(cursor.seek_entry(first), Err(Error::Corrupt));
    assert_eq!(log.cursor(0, false).next(1), Err(Error::Corrupt));
    assert_eq!(log.cursor(0, true).next(1), Err(Error::Corrupt));
}

#[test]
fn segment_rollover_exposes_padding_only_to_group_readers() {
    for unused in [1usize, GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE, 2048] {
        let dir = tempdir().unwrap();
        let log =
            Stream::create_with_segment_size(dir.path(), BaseInfo::ORIGIN, 0, SegmentSize::Small)
                .unwrap();
        let first = log
            .append(&vec![7; log.max_log_body_size() - unused], 1)
            .unwrap();
        let second = log.append(&vec![8; 4096], 2).unwrap();
        drop(log);
        let log = Stream::open(dir.path()).unwrap();
        let mut entries = log.cursor(first.end_lsn, false);
        assert_eq!(entries.next(1), Ok(Next::BlockedByReplayablePoint));
        assert_eq!(entries.next_min_scn(), 2);
        assert_eq!(entries.next(2), Ok(Next::Entry));
        assert_eq!(entries.lsn(), second.lsn);
        assert_eq!(entries.payload(), vec![8; 4096]);
        assert_eq!(entries.next(2), Ok(Next::End));

        let mut groups = log.cursor(first.end_lsn, true);
        assert_eq!(groups.next(0), Ok(Next::Entry));
        if unused < GROUP_HEADER_SIZE + ENTRY_HEADER_SIZE {
            assert_eq!(groups.zero_padding_before(), unused as u32);
        } else {
            assert!(groups.padding());
            assert_eq!(groups.lsn(), first.end_lsn);
            assert_eq!(groups.bytes().len(), unused);
            assert_eq!(groups.next(0), Ok(Next::Entry));
            assert_eq!(groups.zero_padding_before(), 0);
        }
        assert!(!groups.padding());
        assert_eq!(groups.lsn(), SegmentSize::Small.data_bytes());
        assert_eq!(groups.end_lsn(), second.end_lsn);
        assert_eq!(groups.next(0), Ok(Next::End));
    }
}

#[test]
fn empty_and_reused_cursors_do_not_expose_stale_entry_data() {
    let dir = tempdir().unwrap();
    let log = Stream::create(dir.path(), BaseInfo::ORIGIN, 0).unwrap();
    let first = log.append(b"record", 5).unwrap();
    let mut cursor = log.cursor(0, false);
    assert!(cursor.payload().is_empty());
    assert_eq!(cursor.payload_len(), 0);
    assert_eq!(cursor.next(4), Ok(Next::BlockedByReplayablePoint));
    cursor.reuse(first.lsn).unwrap();
    assert_eq!(cursor.next_min_scn(), 0);
    assert_eq!(cursor.next(5), Ok(Next::Entry));
    assert_eq!(cursor.payload(), b"record");
    cursor.reuse(first.end_lsn).unwrap();
    assert_eq!(cursor.next(5), Ok(Next::End));
    assert_eq!(cursor.entry_position(), None);
    assert_eq!(cursor.payload_len(), 0);
    assert_eq!(cursor.scn(), 0);
}
