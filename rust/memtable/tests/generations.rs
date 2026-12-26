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

use std::time::{Duration, Instant};
use memtable::Tablet;

#[test]
fn reserved_write_prevents_rotation_and_old_cursors_never_see_new_slots() {
    let mut tablet = Tablet::<u32>::default();
    let (mut rows, pin) = tablet.try_begin_write().unwrap();
    rows.reserve(b"middle", true);
    drop(rows);
    let drain = tablet.drain().unwrap();
    assert!(tablet.active().draining());
    assert!(tablet.freeze(None).is_err());
    assert!(tablet.try_begin_write().is_none());
    drop(pin);
    drain.wait_until(Instant::now() + Duration::from_secs(1));
    let mut first = tablet.freeze(Some(10)).unwrap().unwrap();
    drop(drain);
    assert!(!tablet.active().draining());
    assert!(tablet.active().read().unwrap().get(b"middle").is_none());
    {
        let mut rows = tablet.write_active();
        for key in [b"middle".as_slice(), b"after", b"tail"] {
            assert!(rows.reserve(key, true).1);
        }
    }
    let mut second = tablet.freeze(Some(20)).unwrap().unwrap();
    let initial = first.page(1).unwrap();
    assert_eq!(initial[0].0.as_ref(), b"middle");
    assert_eq!(initial[0].1.len(), 1);
    assert!(first.page(1).is_none());
    let merged = second.page(3).unwrap();
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[1].0.as_ref(), b"middle");
    assert_eq!(merged[1].1.len(), 2);
    drop((first, second));
    assert!(tablet.detach_decided(9).is_empty());
    assert_eq!(tablet.detach_decided(10).len(), 1);
    assert_eq!(tablet.read().lookup(b"middle").count(), 1);
    assert_eq!(tablet.detach_decided(20).len(), 1);
    assert!(tablet.prune());
}

#[test]
fn scan_runs_stop_at_shared_keys_in_both_directions() {
    use std::ops::Bound::{Excluded, Included, Unbounded};

    let mut tablet = Tablet::<usize>::default();
    let sources: &[&[u8]] = &[
        &[0, 1, 2, 3, 4, 8, 12, 16, 20],
        &[4, 5, 6, 7, 8, 12, 17],
        &[8, 9, 10, 11, 12, 15, 18],
        &[12, 13, 14, 16, 19],
    ];
    let mut expected = std::collections::BTreeMap::<u8, Vec<usize>>::new();
    for (generation, keys) in sources.iter().enumerate() {
        {
            let mut rows = tablet.write_active();
            for (slot, &key) in keys.iter().enumerate() {
                assert!(rows.reserve(&[key], true).1);
                *rows.slot_mut(slot).1 = generation;
                expected.entry(key).or_default().push(generation);
            }
        }
        drop(tablet.freeze(None).unwrap());
    }
    let all = expected.into_iter().collect::<Vec<_>>();
    let read = tablet.read();
    for reverse in [false, true] {
        for (bounds, selected) in [
            ((Unbounded, Unbounded), &all[..]),
            ((Excluded(&[2][..]), Included(&[16][..])), &all[3..=16]),
            ((Included(&[4][..]), Excluded(&[12][..])), &all[4..12]),
            ((Included(&[12][..]), Included(&[12][..])), &all[12..=12]),
            ((Excluded(&[17][..]), Excluded(&[18][..])), &all[0..0]),
        ] {
            let mut wanted = selected.to_vec();
            if reverse {
                wanted.reverse();
            }
            let actual = read
                .range(bounds, reverse)
                .map(|(key, chains)| (key[0], chains.into_iter().copied().collect::<Vec<_>>()))
                .collect::<Vec<_>>();
            assert_eq!(actual, wanted);
        }
    }
    drop(read);
    for limit in [1, 4, 6, 12, 24] {
        let mut cursor = tablet.pin().unwrap();
        let mut actual = Vec::new();
        while let Some(page) = cursor.page(limit) {
            actual.extend(
                page.into_iter()
                    .map(|(key, chains)| (key[0], chains.into_vec())),
            );
        }
        assert_eq!(actual, all);
    }
}

#[test]
fn byte_order_survives_prefix_collisions_removal_and_freeze() {
    let keys: &[&[u8]] = &[
        b"a", b"a\0", b"a\0\0", b"a\0\0\0\0\0\0\0", b"a\0\0\0\0\0\0\0\0",
        b"abcdefgh", b"abcdefgh\0", b"abcdefgh\xff", b"abcdefgi", b"b", b"\xff",
    ];
    let mut tablet = Tablet::<usize>::default();
    {
        let mut rows = tablet.write_active();
        for (i, &key) in keys.iter().enumerate().rev() {
            assert!(rows.reserve(key, true).1);
            let slot = rows.slots().len() - 1;
            *rows.slot_mut(slot).1 = i;
        }
        rows.remove(keys[6]);
        assert_eq!(rows.get(keys[6]), None);
        assert_eq!(rows.get(keys[0]), Some(&0));
        assert_eq!(rows.reserve(keys[7], true), (7, false));
    }
    let mut cursor = tablet.freeze(None).unwrap().unwrap();
    let mut seen = Vec::new();
    while let Some(page) = cursor.page(2) {
        for (key, chains) in page {
            seen.push((key.to_vec(), chains[0]));
        }
    }
    let expected: Vec<_> = keys.iter().enumerate().filter(|(i, _)| *i != 6)
        .map(|(i, key)| (key.to_vec(), i)).collect();
    assert_eq!(seen, expected);
}
