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

//! Independent wire fixtures pin both directions of the checkpoint codec.
//! Each body selects the oldest format that can express its state.
use super::*;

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

fn round_trip(body: Vec<u8>) {
    let image = seal(body);
    let (position, state, redo) = Checkpoint::decode(&image).unwrap();
    assert_eq!(position, Checkpoint::inspect_position(&image).unwrap());
    assert_eq!(position.curr_lsn, 700);
    assert_eq!(position.prev_scn, 50);
    assert!(redo.is_none());
    let native = image.starts_with(b"TXNCKP17");
    let cut = native.then(|| RecordTracker::default().capture(1));
    let frozen = FrozenCheckpoint::capture(
        Arc::new(()),
        1,
        position,
        &state,
        true,
        cut,
        &BTreeMap::new(),
    )
    .unwrap();
    if native {
        let records = frozen.into_records();
        let entries = records.entries().map(|(k, v)| (k.to_vec(), v.to_vec()));
        assert_eq!(
            CheckpointRecords::restore_image(records.head(), entries).unwrap(),
            image
        );
    } else {
        assert_eq!(frozen.into_checkpoint().bytes(), image);
    }
}

#[test]
fn checkpoint_versions_preserve_exact_bytes_through_recovery() {
    const NONE: u64 = u64::MAX;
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
        (
            b"TXNCKP17",
            &[0, 0, 0, 0, 0, 0, 0, NONE, NONE, 0, 1, 4, 0, 0, 0],
        ),
    ];
    for (magic, suffix) in fixtures {
        let mut body = header(magic);
        words(&mut body, &[0, 0]); // No transactions or inline rows.
        words(&mut body, suffix);
        round_trip(body);
    }

    let mut locks = header(b"TXNCKPT8");
    words(&mut locks, &[0, 0, 0, 0, 0, 0, 0, 0, 1]);
    locks.push(1); // Table
    words(&mut locks, &[4]);
    locks.push(2); // Owner category
    words(&mut locks, &[5]);
    locks.push(3); // Share
    words(&mut locks, &[3, 9, 500]);
    round_trip(locks);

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
        round_trip(body);
    }
}

#[test]
fn checkpoint_rejects_unassigned_formats_and_missing_required_sections() {
    for magic in [
        b"TXNCKP15",
        b"TXNCKP16",
        b"TXNCKP18",
        b"TXNCKP01",
        b"TXNCKPT0",
    ] {
        let image = seal(header(magic));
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
        let mut body = header(magic);
        words(&mut body, &vec![0; fields + 2]);
        let image = seal(body);
        assert_eq!(Checkpoint::inspect_position(&image).unwrap().curr_lsn, 700);
        assert!(matches!(
            Checkpoint::decode(&image),
            Err(Error::InvalidCheckpoint)
        ));
    }
}
