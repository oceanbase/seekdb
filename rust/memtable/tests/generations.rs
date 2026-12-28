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

use memtable::Tablet;
use std::time::{Duration, Instant};

#[test]
fn reserved_write_prevents_rotation_and_old_cursors_never_see_new_keys() {
    let mut tablet = Tablet::<u32>::default();
    let (rows, pin) = tablet.try_begin_write().ok().unwrap();
    rows.reserve(b"middle", true);
    let drain = tablet.drain().unwrap();
    assert!(tablet.draining());
    assert!(tablet.freeze(None).is_err());
    assert!(tablet.try_begin_write().is_err());
    drop(pin);
    drain.wait_until(Instant::now() + Duration::from_secs(1));
    let mut first = tablet.freeze(Some(10)).unwrap().unwrap();
    drop(drain);
    assert!(!tablet.draining());
    assert!(tablet.active().is_empty());
    {
        let rows = tablet.active();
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
    assert_eq!(tablet.read().lookup(b"middle").len(), 1);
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
            let rows = tablet.active();
            for &key in *keys {
                assert!(rows.reserve_prepared([key].into(), generation).1);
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
                .map(|(key, chains)| (key[0], chains.into_vec()))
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
        b"a",
        b"a\0",
        b"a\0\0",
        b"a\0\0\0\0\0\0\0",
        b"a\0\0\0\0\0\0\0\0",
        b"abcdefgh",
        b"abcdefgh\0",
        b"abcdefgh\xff",
        b"abcdefgi",
        b"b",
        b"\xff",
    ];
    let mut tablet = Tablet::<usize>::default();
    {
        let rows = tablet.active();
        for (i, &key) in keys.iter().enumerate().rev() {
            assert!(rows.reserve_prepared(key.into(), i).1);
        }
        rows.remove(keys[6]);
        assert_eq!(rows.get(keys[6]), None);
        assert_eq!(rows.get(keys[0]), Some(0));
        assert_eq!(rows.reserve(keys[7], true), (7, false));
    }
    let mut cursor = tablet.freeze(None).unwrap().unwrap();
    let mut seen = Vec::new();
    while let Some(page) = cursor.page(2) {
        for (key, chains) in page {
            seen.push((key.to_vec(), chains[0]));
        }
    }
    let expected: Vec<_> = keys
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 6)
        .map(|(i, key)| (key.to_vec(), i))
        .collect();
    assert_eq!(seen, expected);
}

#[test]
fn drain_preserves_inflight_chains_and_covers_every_key() {
    use std::sync::Arc;

    let mut tablet = Tablet::<Arc<usize>>::default();
    {
        let rows = tablet.active();
        for n in (0..2048_u16).rev() {
            rows.reserve_prepared(n.to_be_bytes().into(), Arc::new(n as usize));
        }
    }
    let key = 2047_u16.to_be_bytes();
    let (chain, inserted, pin) = tablet.try_reserve_one(&key).ok().unwrap();
    assert!(!inserted);
    let (_, inserted, _) = tablet.try_reserve_one(b"high").ok().unwrap();
    assert!(inserted);
    let (again, inserted, pending) = tablet.try_reserve_one(&key).ok().unwrap();
    assert!(!inserted);
    assert!(Arc::ptr_eq(&again, &chain));
    drop(pin);
    let drain = tablet.drain().unwrap();
    assert!(tablet.try_reserve_one(&key).is_err());
    assert!(tablet.try_reserve_one(&[0, 0]).is_err());
    assert!(tablet.freeze(None).is_err());
    drop(pending);
    drop(tablet.freeze(Some(42)).unwrap());
    drop(drain);
    assert_eq!(tablet.frozen_count(), 1);

    {
        let rows = tablet.active();
        for n in 0..2048_u16 {
            rows.reserve_prepared(n.to_be_bytes().into(), Arc::new(1000 + n as usize));
        }
    }
    for n in 0..2048_u16 {
        let k = n.to_be_bytes();
        let read = tablet.read();
        let values: Vec<_> = read.lookup(&k).into_iter().map(|x| *x).collect();
        assert_eq!(values, [1000 + n as usize, n as usize]);
    }
    drop(tablet.detach_decided(42));
    assert_eq!(tablet.frozen_count(), 0);
    assert_eq!(tablet.read().lookup(&key).len(), 1);
    assert_eq!(tablet.read().lookup(b"high").len(), 0);
}

#[test]
fn paged_exports_and_batch_edits_preserve_order() {
    use std::ops::Bound::{Excluded, Included};

    let tablet = Tablet::<usize>::default();
    {
        let rows = tablet.active();
        for i in 0..2048_u16 {
            let n = i.wrapping_mul(37) % 2048;
            rows.reserve_prepared(n.to_be_bytes().into(), n as usize);
        }
    }
    let mut cursor = tablet.pin().unwrap();
    let mut seen = cursor.page(37).unwrap();
    while let Some(page) = cursor.page(37) {
        seen.extend(page);
    }
    assert_eq!(seen.len(), 2048);
    for (n, (key, chains)) in seen.iter().enumerate() {
        assert_eq!(key.as_ref(), (n as u16).to_be_bytes());
        assert_eq!(chains.as_slice(), [n]);
    }
    drop(cursor);
    {
        let (rows, _pin) = tablet.try_begin_write().ok().unwrap();
        for n in (0..2048_u16).step_by(3) {
            let key = n.to_be_bytes();
            assert_eq!(rows.remove(&key).1, n as usize);
            assert!(rows.reserve_prepared(key.into(), n as usize + 1000).1);
            assert!(!rows.reserve(&key, true).1);
        }
    }
    let rows = tablet.active();
    let range = (Excluded(&[0, 7][..]), Included(&[7, 245][..]));
    let expected = (8..=2037)
        .rev()
        .map(|n| if n % 3 == 0 { n + 1000 } else { n });
    assert!(rows.range(range).rev().map(|(_, v)| v).eq(expected));
    assert_eq!(rows.len(), 2048);
}

#[test]
fn range_includes_both_boundaries_and_allows_other_writes() {
    use std::ops::Bound::Included;
    let tablet = Tablet::<usize>::default();
    for n in 0..2048_u16 {
        tablet
            .active()
            .reserve_prepared(n.to_be_bytes().into(), n as usize);
    }
    let bounds = (Included(&[2, 0][..]), Included(&[4, 0][..]));
    let read = tablet.active();
    assert!(read.range(bounds).map(|(_, n)| n).eq(512..=1024));
    assert!(tablet.try_reserve_one(&[0, 1]).is_ok());
    assert!(tablet.try_reserve_one(&[7, 1]).is_ok());
}

#[test]
fn paged_scan_preserves_existing_rows_after_late_insert() {
    for n in [4_097_u32, 65_537] {
        let mut tablet = Tablet::<u32>::default();
        {
            let rows = tablet.active();
            for i in 0..n {
                let key = (i * 37) % n;
                rows.reserve_prepared(key.to_be_bytes().into(), key);
            }
        }
        let high = n.to_be_bytes();
        let (_, inserted, pin) = tablet.try_reserve_one(&high).ok().unwrap();
        assert!(inserted);
        assert!(tablet.freeze(Some(1)).is_err());
        drop(pin);
        let mut cursor = tablet.freeze(Some(1)).unwrap().unwrap();
        let mut seen = 0_u32;
        while let Some(page) = cursor.page(257) {
            for (key, values) in page {
                assert_eq!(key.as_ref(), seen.to_be_bytes());
                assert_eq!(values.as_slice(), [if seen == n { 0 } else { seen }]);
                seen += 1;
            }
        }
        assert_eq!(seen, n + 1);
    }
}

#[test]
fn repeated_keys_across_generations_return_all_versions_in_order() {
    let mut tablet = Tablet::<u16>::default();
    for offset in [0_u16, 64] {
        {
            let rows = tablet.active();
            for n in offset..offset + 2048 {
                rows.reserve_prepared(n.to_be_bytes().into(), n + offset);
            }
        }
        if offset == 0 {
            drop(tablet.freeze(Some(1)).unwrap());
        }
    }

    let inputs = [127_u16, 128, 128, 191, 192, 191, 0, 2111, 2112].map(u16::to_be_bytes);
    let keys = inputs.each_ref().map(|key| key.as_slice());
    let read = tablet.read();
    let values = keys.map(|key| read.lookup(key).into_vec());
    assert_eq!(
        values,
        [
            vec![191, 127],
            vec![192, 128],
            vec![192, 128],
            vec![255, 191],
            vec![256, 192],
            vec![255, 191],
            vec![0],
            vec![2175],
            vec![],
        ]
    );
}

#[test]
fn competing_reservations_share_one_chain_and_pin_the_generation() {
    use std::sync::{Arc, Barrier};

    let mut tablet = Tablet::<Arc<u32>>::default();
    let key = b"contended";
    let read = tablet.read();
    let ready = Barrier::new(9);
    let reservations = std::thread::scope(|scope| {
        let jobs = (0..8)
            .map(|_| {
                let tablet = &tablet;
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    tablet.try_reserve_one(key).ok().unwrap()
                })
            })
            .collect::<Vec<_>>();
        assert!(read.lookup(key).is_empty());
        ready.wait();
        drop(read);
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(reservations.iter().filter(|(_, new, _)| *new).count(), 1);
    {
        let read = tablet.read();
        let stored = read.lookup(key).pop().unwrap();
        assert!(reservations
            .iter()
            .all(|(row, _, _)| Arc::ptr_eq(row, &stored)));
    }
    assert!(tablet.freeze(None).is_err());
    drop(reservations);
    assert!(tablet.freeze(None).unwrap().is_some());
}

#[test]
fn cursor_survives_growth_between_pages_without_revisiting_keys() {
    let tablet = Tablet::<u32>::default();
    for i in 0..2048u32 {
        tablet
            .active()
            .reserve_prepared((2 * i).to_be_bytes().into(), 2 * i);
    }
    let mut cursor = tablet.pin().unwrap();
    let first = cursor.page(13).unwrap();
    assert_eq!(first.last().unwrap().1.as_slice(), [24]);
    for i in 0..4096u32 {
        tablet
            .active()
            .reserve_prepared((2 * i + 1).to_be_bytes().into(), 2 * i + 1);
    }
    let mut last = 24;
    let mut evens = 13;
    while let Some(page) = cursor.page(23) {
        for (key, chains) in page {
            let n = chains[0];
            assert!(n > last && n <= 4094);
            assert_eq!(key.as_ref(), n.to_be_bytes());
            if n % 2 == 0 {
                evens += 1;
            }
            last = n;
        }
    }
    assert_eq!((evens, last), (2048, 4094));
}

#[test]
fn a_retained_key_cannot_count_a_reinserted_row_twice() {
    let table = Tablet::<u32>::default();
    let rows = table.active();
    for key in 0..32u8 {
        assert!(rows.reserve(&[key], true).1);
    }
    let retained = rows.remove(&[0]);
    assert!(rows.reserve_prepared(std::sync::Arc::from([0]), 99).1);
    let hits: Vec<_> = rows.sampled()
        .filter(|(key, _)| key == &retained.0)
        .map(|(_, value)| value)
        .collect();
    assert_eq!(hits, [99]);
}
