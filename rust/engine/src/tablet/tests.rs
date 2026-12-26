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

use super::{Backfill, Error, TabletId, TabletStore};
use ::kv::KVStore;
use transaction::{EffectKind, ExternalEffectId, StorageEffect};

const TABLET: TabletId = TabletId(42);

fn store(root: &tempfile::TempDir) -> TabletStore {
    let kv = KVStore::open(root.path().join("kv")).unwrap();
    TabletStore::open_with_store(root.path(), kv_api::Store::new(kv)).unwrap()
}

fn replay(store: &TabletStore, tag: u8, payload: &[u8]) -> Result<(), Error> {
    let kind = EffectKind::External(ExternalEffectId::new(tag).unwrap());
    store.install_tablet_effect(&StorageEffect { kind, payload }, 51, 121, |_, _, _| {
        panic!("replay of staged or already published data must not request source rows")
    })
}

fn words(fields: &[u64]) -> Vec<u8> {
    fields
        .iter()
        .flat_map(|field| field.to_be_bytes())
        .collect()
}

#[test]
fn replay_of_staged_index_rows_is_idempotent_across_reopen() {
    let root = tempfile::tempdir().unwrap();
    let attempt = words(&[TABLET.0, 7, 10, 1]);
    let mut batch = attempt.clone();
    batch.extend(b"\0\0\0\x01\0\0\0\x01kv");
    {
        let db = store(&root);
        db.register_roots(&[TABLET], Some(Backfill::Reserved))
            .unwrap();
        replay(&db, 8, &attempt).unwrap();
        replay(&db, 8, &batch).unwrap();
    }
    let db = store(&root);
    replay(&db, 8, &attempt).unwrap();
    replay(&db, 8, &batch).unwrap();
    let mut conflicting = batch.clone();
    *conflicting.last_mut().unwrap() = b'w';
    assert!(matches!(replay(&db, 8, &conflicting), Err(Error::Corrupt)));
    let pinned = db.pin(TABLET).unwrap();
    assert_eq!(pinned.coverage(), None);
    let mut image = Vec::new();
    pinned.write_image(&mut image, 50, 120).unwrap();
    let mut expected = b"OBTAB006".to_vec();
    expected.extend(words(&[TABLET.0, 0, 0, 0, 1, 0, 7, 0]));
    expected.extend(attempt);
    expected.extend(words(&[0])); // No column sums.
    expected.push(0); // Value at the held snapshot.
    expected.extend(words(&[10]));
    expected.extend(b"\0\0\0\x01\0\0\0\x01kv\x02");
    assert_eq!(image, expected);
}

#[test]
fn published_tablet_image_preserves_column_sums_and_rejects_a_conflicting_finish() {
    let source = tempfile::tempdir().unwrap();
    let source_store = store(&source);
    source_store.register(TABLET).unwrap();
    let source_view = source_store.pin(TABLET).unwrap();
    let mut image = b"OBTAB006".to_vec();
    // Coverage, history floor, sequence, baseline and published snapshot.
    image.extend(words(&[TABLET.0, 50, 120, 10, 1, 8, 7, 10]));
    image.extend([0; 32]); // No pending attempt.
    let sums = [(30, 3_u32, (1_u128 << 90) + 30), (10, 3, 300)];
    for (version, column, sum) in sums {
        image.extend(words(&[version]));
        image.extend(column.to_be_bytes());
        image.extend(sum.to_be_bytes());
    }
    image.extend(words(&[0]));
    image.push(2);
    let destination = tempfile::tempdir().unwrap();
    let db = store(&destination);
    db.read_image(&source_view, 50, image.as_slice()).unwrap();
    replay(&db, 9, &words(&[TABLET.0, 7, 10, 1, 50, 120])).unwrap();
    assert!(matches!(
        replay(&db, 9, &words(&[TABLET.0, 7, 11, 1, 50, 120])),
        Err(Error::StaleRoot)
    ));
    let pinned = db.pin(TABLET).unwrap();
    // A byte swap in both writes can cancel out during a round trip.
    let restored = pinned
        .major_sums(50)
        .unwrap()
        .map(|row| {
            let row = row.unwrap();
            (row.version, row.column, row.sum)
        })
        .collect::<Vec<_>>();
    assert_eq!(restored, sums);
    let mut exported = Vec::new();
    pinned.write_image(&mut exported, 50, 120).unwrap();
    assert_eq!(exported, image);
}
