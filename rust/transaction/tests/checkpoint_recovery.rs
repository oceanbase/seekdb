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

//! Import historical transaction images against a durable WAL boundary.
//! Fixtures are independent of the current checkpoint writer.

use checksum::crc64;
use transaction::{Checkpoint, CheckpointRecords, Error, Recovery, TabletId, TabletPublication};
use wal::{BaseInfo, Stream};

const POSITION: BaseInfo = BaseInfo {
    curr_lsn: 700,
    prev_lsn: 600,
    prev_scn: 50,
    prev_log_id: 6,
    prev_accumulated_checksum: 22,
};

const NONE: u64 = u64::MAX;
const NATIVE_SECTIONS: &[u64] = &[0, 0, 0, 0, 0, 0, 0, NONE, NONE, 0, 1, 4, 0, 0, 0];

fn words(bytes: &mut Vec<u8>, fields: &[u64]) {
    bytes.extend(fields.iter().flat_map(|word| word.to_le_bytes()));
}

fn seal(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.extend(crc64(&bytes).to_le_bytes());
    bytes
}

fn header(magic: &[u8; 8]) -> Vec<u8> {
    let mut bytes = magic.to_vec();
    // Applied WAL position, latest version, reserved transaction ID.
    words(&mut bytes, &[700, 600, 50, 6, 22, 42, 11]);
    bytes
}

fn metadata_only(magic: &[u8; 8], sections: &[u64]) -> Vec<u8> {
    let mut body = header(magic);
    words(&mut body, &[0, 0]); // No transactions or inline rows.
    words(&mut body, sections);
    body
}

fn recover_and_checkpoint(body: Vec<u8>) {
    let image = seal(body);
    let dir = tempfile::tempdir().unwrap();
    let wal = Stream::create(dir.path(), POSITION, 0).unwrap();
    let mut recovery = Recovery::open(wal, Some(&image)).unwrap();
    assert_eq!(Checkpoint::inspect_position(&image).unwrap(), POSITION);
    assert_eq!(recovery.required_wal_lsn(), POSITION.curr_lsn);
    assert_eq!(recovery.checkpoint_scn(), POSITION.prev_scn);
    if image.starts_with(b"TXNCKP10") {
        assert_eq!(
            recovery.seal(POSITION.curr_lsn),
            Err(Error::PhysicalMergeRequired)
        );
        recovery
            .validate_physical_coverage(&[TabletPublication {
                tablet: TabletId(4),
                from_exclusive: 0,
                through: 20,
                replay_lsn: 650,
            }])
            .unwrap();
    }
    recovery.seal(POSITION.curr_lsn).unwrap();
    let engine = recovery.promote().unwrap();
    let view = engine.snapshot(None).unwrap();
    assert_eq!(view.version(), 42);
    if image.starts_with(b"TXNCKP11") {
        assert_eq!(
            view.reader()
                .read_batch(&view, TabletId(4), &[b"k"])
                .unwrap(),
            [Some(b"v".to_vec())]
        );
    }

    if image.starts_with(b"TXNCKP17") {
        let records = engine.checkpoint_records(None).unwrap();
        let entries = records.entries().map(|(k, v)| (k.to_vec(), v.to_vec()));
        assert_eq!(
            CheckpointRecords::restore_image(records.head(), entries).unwrap(),
            image
        );
    } else if image.starts_with(b"TXNCKP14") {
        // No reader pins version 20 after restart. The next checkpoint
        // advances the read floor to 42 and fits the base format.
        assert_eq!(engine.reader().oldest_readable_version(), Ok(42));
        let base = metadata_only(b"TXNCKPT1", &[]);
        assert_eq!(engine.checkpoint().unwrap().bytes(), seal(base));
    } else {
        assert_eq!(engine.checkpoint().unwrap().bytes(), image);
    }
}

#[test]
fn engine_restores_and_rewrites_historical_checkpoints() {
    let fixtures: &[(&[u8; 8], &[u64])] = &[
        (b"TXNCKPT1", &[]),
        (b"TXNCKPT2", &[1, 4, 9]),
        (b"TXNCKPT3", &[0, 1, 4, 9]),
        (b"TXNCKPT4", &[0, 0, 9]),
        (b"TXNCKPT5", &[0, 0, 0, 1, 4, 9]),
        (b"TXNCKPT6", &[0, 0, 0, 0, 1, 4, 9]),
        (b"TXNCKPT7", &[0, 0, 0, 0, 0, 1, 4, 9]),
        (b"TXNCKPT9", &[0, 0, 0, 0, 0, 0, 0, 23]),
        (b"TXNCKP10", &[0, 0, 0, 0, 0, 0, 0, NONE, 1, 4, 0, 20, 650]),
        (b"TXNCKP13", &[0, 0, 0, 0, 0, 0, 0, NONE, 0, 1, 4]),
        (b"TXNCKP14", &[0, 0, 0, 0, 0, 0, 0, NONE, 20, 0, 0]),
        (b"TXNCKP17", NATIVE_SECTIONS),
    ];
    for (magic, suffix) in fixtures {
        recover_and_checkpoint(metadata_only(magic, suffix));
    }

    let mut locks = header(b"TXNCKPT8");
    words(&mut locks, &[0, 0, 0, 0, 0, 0, 0, 0, 1]);
    locks.push(1); // Table
    words(&mut locks, &[4]);
    locks.push(2); // Owner category
    words(&mut locks, &[5]);
    locks.push(3); // Share
    words(&mut locks, &[3, 9, 500]);
    recover_and_checkpoint(locks);

    for magic in [b"TXNCKP11", b"TXNCKP12"] {
        let mut body = header(magic);
        words(&mut body, &[1, 3, 2, 1]); // One transaction, part 2, sequence 1.
        body.push(2); // Committed
        words(&mut body, &[9, 0, 1, 4, 3, 1, 1]); // No undo, one row, one-byte key.
        if magic == b"TXNCKP11" {
            words(&mut body, &[1]);
            body.extend([1, b'k', b'v']); // Previously absent.
        } else {
            words(&mut body, &[(1 << 62) | 16]);
            body.extend([2, b'k']); // Previously present, one-column NULL delta.
            body.extend([0xff; 4]);
            body.extend([0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0]);
        }
        words(&mut body, &[0, 0, 0, 0, 0, 0, 0, NONE, 0]);
        recover_and_checkpoint(body);
    }
}

#[test]
fn import_rejects_unknown_tags_and_empty_required_sections() {
    let dir = tempfile::tempdir().unwrap();
    let wal = Stream::create(dir.path(), BaseInfo::ORIGIN, 0).unwrap();
    // A valid image ahead of the WAL can be imported but cannot be sealed yet.
    let native = seal(metadata_only(b"TXNCKP17", NATIVE_SECTIONS));
    let mut recovery = Recovery::open_for_import(wal.clone(), Some(&native)).unwrap();
    assert_eq!(
        recovery.seal(POSITION.curr_lsn),
        Err(Error::ReplayIncomplete)
    );

    let rejects = |image: &[u8]| {
        assert!(matches!(
            Recovery::open_for_import(wal.clone(), Some(image)),
            Err(Error::InvalidCheckpoint)
        ));
    };
    for magic in [
        b"TXNCKP15",
        b"TXNCKP16",
        b"TXNCKP18",
        b"TXNCKP01",
        b"TXNCKPT0",
    ] {
        let image = seal(metadata_only(magic, NATIVE_SECTIONS));
        rejects(&image);
        assert_eq!(
            Checkpoint::inspect_position(&image),
            Err(Error::InvalidCheckpoint)
        );
    }
    for (magic, fields) in [
        (b"TXNCKPT2", 1),
        (b"TXNCKPT3", 2),
        (b"TXNCKPT4", 3),
        (b"TXNCKPT5", 4),
        (b"TXNCKPT6", 5),
        (b"TXNCKPT7", 6),
        (b"TXNCKPT8", 7),
        (b"TXNCKP10", 9),
    ] {
        let image = seal(metadata_only(magic, &vec![0; fields]));
        assert_eq!(Checkpoint::inspect_position(&image).unwrap(), POSITION);
        rejects(&image);
    }
}
