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

type Tablet<C> = memtable::Tablet<C, Option<u64>>;

fn covered(through: u64) -> impl Fn(&Option<u64>) -> bool {
    move |cut| cut.is_some_and(|end| end <= through)
}

#[test]
fn reserved_write_prevents_rotation_and_old_cursors_never_see_new_slots() {
    let mut tablet = Tablet::<u32>::default();
    let mut batch = vec![(b"middle".as_slice().into(), 0)];
    let pin = tablet
        .try_reserve_batch(&mut batch, |_, _, inserted| assert!(inserted))
        .ok()
        .unwrap();
    let drain = tablet.drain().unwrap();
    assert!(tablet.draining());
    assert!(tablet.freeze(|| unreachable!()).is_err());
    batch.push((b"blocked".as_slice().into(), 1));
    assert!(
        tablet
            .try_reserve_batch(&mut batch, |_, _, _| unreachable!())
            .is_err()
    );
    drop(pin);
    drain.wait_until(Instant::now() + Duration::from_secs(1));
    let mut first = tablet.freeze(|| Some(10)).unwrap().unwrap();
    drop(drain);
    assert!(!tablet.draining());
    assert!(tablet.read_active().slots().next().is_none());
    {
        let mut rows = tablet.write_active();
        for key in [b"middle".as_slice(), b"after", b"tail"] {
            assert!(rows.reserve(key, true).1);
        }
    }
    let mut second = tablet.freeze(|| Some(20)).unwrap().unwrap();
    let initial = first.page(1).unwrap();
    assert_eq!(initial[0].0.as_ref(), b"middle");
    assert_eq!(initial[0].1.len(), 1);
    assert!(first.page(1).is_none());
    let merged = second.page(3).unwrap();
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[1].0.as_ref(), b"middle");
    assert_eq!(merged[1].1.len(), 2);
    drop((first, second));
    assert!(tablet.detach_frozen(covered(9)).is_empty());
    assert_eq!(tablet.detach_frozen(covered(10)).len(), 1);
    assert_eq!(tablet.read().lookup(b"middle").count(), 1);
    assert_eq!(tablet.detach_frozen(covered(20)).len(), 1);
    assert!(tablet.prune());
}

#[test]
fn a_reserved_writer_can_still_probe_a_detached_partition() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let charged = Arc::new(AtomicUsize::new(128));
    let mut tablet = Tablet::<usize>::default();
    tablet.write_active().reserve_prepared(b"k".as_slice().into(), 42);
    drop(tablet.freeze(|| Some(10)).unwrap());
    let (_, inserted, pin) = tablet.try_reserve_one(b"k").ok().unwrap();
    assert!(inserted);
    let prior = tablet.older_for(b"k").next().unwrap().clone();
    let detached = tablet.detach_frozen(covered(10));
    assert_eq!(detached.len(), 1);
    detached[0].retire_bytes(charged.clone(), 128);
    drop(detached);
    assert!(tablet.older_for(b"k").next().is_none());
    assert_eq!(prior.read().unwrap().get(b"k"), Some(&42));
    assert_eq!(charged.load(Ordering::Relaxed), 128);
    drop(prior);
    assert_eq!(charged.load(Ordering::Relaxed), 0);
    drop(pin);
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
            for &key in *keys {
                assert!(rows.reserve_prepared([key].into(), generation).1);
                expected.entry(key).or_default().push(generation);
            }
        }
        drop(tablet.freeze(|| None).unwrap());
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
        let mut rows = tablet.write_active();
        for (i, &key) in keys.iter().enumerate().rev() {
            assert!(rows.reserve_prepared(key.into(), i).1);
        }
        rows.remove(keys[6]);
        assert_eq!(rows.get(keys[6]), None);
        assert_eq!(rows.get(keys[0]), Some(&0));
        assert_eq!(rows.reserve(keys[7], true), (7, false));
    }
    let mut cursor = tablet.freeze(|| None).unwrap().unwrap();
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
fn point_views_retry_after_a_split_or_freeze() {
    let mut tablet = Tablet::<u16>::default();
    let key = 2047_u16.to_be_bytes();
    let original = tablet.point_view().unwrap();
    assert_eq!(original.lookup(&key, |v| v.copied()), Some(None));
    {
        let mut rows = tablet.write_active();
        for n in 0..2048_u16 {
            rows.reserve_prepared(n.to_be_bytes().into(), n);
        }
    }
    assert_eq!(original.lookup(&key, |v| v.copied()), Some(Some(2047)));
    let index = tablet.sources().next().unwrap().clone();
    tablet.apply_admission_update(index.wait_for_admission(1).unwrap());
    assert_eq!(original.lookup(&key, |v| v.copied()), None);
    let split = tablet.point_view().unwrap();
    assert_eq!(split.lookup(&key, |v| v.copied()), Some(Some(2047)));
    drop(tablet.freeze(|| Some(1)).unwrap());
    assert_eq!(split.lookup(&key, |v| v.copied()), None);
    assert!(tablet.point_view().is_none());
    assert_eq!(
        tablet.read_key(&key).lookup(&key).copied().next(),
        Some(2047)
    );
}

#[test]
fn point_views_retry_when_publication_moves_a_key_or_the_tablet_is_removed() {
    use std::sync::{Arc, Mutex};

    let mut tablet = Tablet::<Arc<Mutex<u32>>>::default();
    let key = b"published";
    tablet
        .write_active()
        .reserve_prepared(key.as_slice().into(), Arc::new(Mutex::new(42)));
    let view = tablet.point_view().unwrap();
    tablet.publish_prefix(key.as_slice().into(), 1, std::convert::identity, |target, source| {
        *target.lock().unwrap() = *source.lock().unwrap();
    });
    assert_eq!(view.lookup(key, |v| v.is_some()), None);
    assert!(tablet.point_view().is_none());
    let read = tablet.read_key(key);
    assert_eq!(*read.lookup(key).next().unwrap().lock().unwrap(), 42);

    let other = Tablet::<u32>::default();
    let detached = other.point_view().unwrap();
    drop(other);
    assert_eq!(detached.lookup(key, |v| v.is_some()), None);
}

#[test]
fn split_preserves_inflight_chains_and_drain_covers_every_range() {
    use std::sync::Arc;

    let mut tablet = Tablet::<Arc<usize>>::default();
    {
        let mut rows = tablet.write_active();
        for n in (0..2048_u16).rev() {
            rows.reserve_prepared(n.to_be_bytes().into(), Arc::new(n as usize));
        }
    }
    let key = 2047_u16.to_be_bytes();
    let (chain, inserted, pin) = tablet.try_reserve_one(&key).ok().unwrap();
    assert!(!inserted);
    let index = {
        let _busy = tablet.write_active();
        tablet.try_reserve_one(&key).err().unwrap()
    };
    let update = index.wait_for_admission(1).unwrap();
    tablet.apply_admission_update(update);

    // A reader in the low range need not delay a high-key insert. A batch
    // must release earlier locks if another range is unavailable.
    let low = tablet.read_key(&[0, 0]);
    let (_, inserted, _) = tablet.try_reserve_one(b"high").ok().unwrap();
    assert!(inserted);
    assert!(tablet.try_reserve_one(&[0, 0]).is_err());
    drop(low);
    let high = tablet.read_key(&key);
    let mut batch = vec![
        (Arc::from([0, 0, 1]), Arc::new(10)),
        (Arc::from(key), Arc::new(20)),
    ];
    assert!(
        tablet
            .try_reserve_batch(&mut batch, |_, _, _| unreachable!())
            .is_err()
    );
    assert_eq!(batch.len(), 2);
    let mut low_only = vec![batch[0].clone()];
    let mut inserted = Vec::new();
    drop(
        tablet
            .try_reserve_batch(&mut low_only, |_, value, new| inserted.push((*value, new)))
            .ok()
            .unwrap(),
    );
    assert_eq!(inserted, [(10, true)]);
    drop(high);
    let mut values = Vec::new();
    let batch_pin = tablet
        .try_reserve_batch(&mut batch, |i, value, new| values.push((i, *value, new)))
        .ok()
        .unwrap();
    assert_eq!(values, [(0, 10, false), (1, 2047, false)]);
    drop(batch_pin);

    let (again, pending) = tablet.try_pin_existing(|get| get(&key)).unwrap();
    assert!(Arc::ptr_eq(&again, &chain));
    drop(pin);
    let drain = tablet.drain().unwrap();
    assert!(tablet.try_reserve_one(&key).is_err());
    assert!(tablet.try_reserve_one(&[0, 0]).is_err());
    assert!(tablet.freeze(|| unreachable!()).is_err());
    drop(pending);
    drop(tablet.freeze(|| Some(42)).unwrap());
    drop(drain);
    assert_eq!(tablet.frozen_count(), 1);

    {
        let mut rows = tablet.write_active();
        for n in 0..2048_u16 {
            rows.reserve_prepared(n.to_be_bytes().into(), Arc::new(1000 + n as usize));
        }
    }
    for n in 0..2048_u16 {
        let k = n.to_be_bytes();
        let read = tablet.read_key(&k);
        let values: Vec<_> = read.lookup(&k).map(|x| **x).collect();
        assert_eq!(values, [1000 + n as usize, n as usize]);
    }
    drop(tablet.detach_frozen(covered(42)));
    assert_eq!(tablet.frozen_count(), 0);
    assert_eq!(tablet.read().lookup(&key).count(), 1);
    assert_eq!(tablet.read().lookup(b"high").count(), 0);
}

#[test]
fn split_respects_paged_exports_and_preserves_order_after_batch_edits() {
    use std::ops::Bound::{Excluded, Included};

    let mut tablet = Tablet::<usize>::default();
    {
        let mut rows = tablet.write_active();
        for i in 0..2048_u16 {
            let n = i.wrapping_mul(37) % 2048;
            rows.reserve_prepared(n.to_be_bytes().into(), n as usize);
        }
    }
    let index = tablet.sources().next().unwrap().clone();
    // The tablet may disappear before the caller gets exclusive access.
    let abandoned = index.wait_for_admission(1).unwrap();
    assert!(index.wait_for_admission(2).is_none());
    drop(abandoned);
    let request = index.wait_for_admission(2).unwrap();
    let mut cursor = tablet.pin().unwrap();
    let mut seen = cursor.page(37).unwrap();
    tablet.apply_admission_update(request);
    assert!(index.wait_for_admission(2).is_none());
    while let Some(page) = cursor.page(37) {
        seen.extend(page);
    }
    assert_eq!(seen.len(), 2048);
    for (n, (key, chains)) in seen.iter().enumerate() {
        assert_eq!(key.as_ref(), (n as u16).to_be_bytes());
        assert_eq!(chains.as_slice(), [n]);
    }
    drop(cursor);
    let update = index.wait_for_admission(3).unwrap();
    tablet.apply_admission_update(update);
    assert!(index.wait_for_admission(4).is_none());
    let low = tablet.read_key(&[0, 0]);
    assert!(tablet.try_reserve_one(&[7, 255]).is_ok());
    drop(low);
    {
        let mut rows = tablet.write_active();
        for n in (0..2048_u16).step_by(3) {
            let key = n.to_be_bytes();
            assert_eq!(rows.remove(&key).1, n as usize);
            assert!(rows.reserve_prepared(key.into(), n as usize + 1000).1);
            assert!(!rows.reserve(&key, true).1);
        }
    }
    // Probe every key in one batch, including all exact partition boundaries.
    let mut batch = (0..2048_u16)
        .map(|n| (n.to_be_bytes().into(), usize::MAX))
        .collect();
    let mut found = Vec::new();
    let pin = tablet
        .try_reserve_batch(&mut batch, |_, value, new| found.push((value, new)))
        .ok()
        .unwrap();
    drop(pin);
    let expected = (0..2048).map(|n| (if n % 3 == 0 { n + 1000 } else { n }, false));
    assert!(found.into_iter().eq(expected));

    let rows = tablet.read_active();
    let range = (Excluded(&[0, 7][..]), Included(&[7, 245][..]));
    let expected = (8..=2037)
        .rev()
        .map(|n| if n % 3 == 0 { n + 1000 } else { n });
    assert!(rows.range(range).rev().map(|(_, v)| *v).eq(expected));
    assert_eq!(rows.slot_count(), 2048);
    assert!(rows
        .slots()
        .enumerate()
        .all(|(i, entry)| rows.slot(i) == entry));
}

#[test]
fn split_request_after_rotation_cannot_move_frozen_keys_into_a_new_generation() {
    let mut tablet = Tablet::<usize>::default();
    {
        let mut rows = tablet.write_active();
        for n in 0..2048_u16 {
            rows.reserve_prepared(n.to_be_bytes().into(), n as usize);
        }
    }
    let stale = tablet.sources().next().unwrap().clone();
    let request = stale.wait_for_admission(1).unwrap();
    drop(tablet.freeze(|| Some(10)).unwrap());
    tablet.write_active().reserve(b"next", true);

    tablet.apply_admission_update(request);
    assert_eq!(tablet.read_active().slot_count(), 1);
    drop(tablet.detach_frozen(covered(10)));
    assert_eq!(tablet.read().lookup(&2047_u16.to_be_bytes()).count(), 0);
    assert_eq!(tablet.read().lookup(b"next").count(), 1);
}

#[test]
fn split_scan_includes_both_boundaries_and_leaves_unrelated_ranges_writable() {
    use std::ops::Bound::Included;
    let mut tablet = Tablet::<usize>::default();
    {
        let mut rows = tablet.write_active();
        for n in 0..2048_u16 {
            rows.reserve_prepared(n.to_be_bytes().into(), n as usize);
        }
    }
    let index = tablet.sources().next().unwrap().clone();
    let update = index.wait_for_admission(1).unwrap();
    tablet.apply_admission_update(update);
    let bounds = (Included(&[2, 0][..]), Included(&[4, 0][..]));
    let read = tablet.read_active_range(bounds);
    assert!(read.range(bounds).map(|(_, n)| *n).eq(512..=1024));
    assert!(tablet.try_reserve_one(&[0, 1]).is_ok());
    assert!(tablet.try_reserve_one(&[7, 1]).is_ok());
}

#[test]
fn late_contention_separates_key_ranges_without_losing_existing_rows() {
    for n in [4_097_u32, 65_537] {
        let mut tablet = Tablet::<u32>::default();
        {
            let mut rows = tablet.write_active();
            for i in 0..n {
                let key = (i * 37) % n;
                rows.reserve_prepared(key.to_be_bytes().into(), key);
            }
        }
        let high = n.to_be_bytes();
        let index = {
            let _busy = tablet.write_active();
            tablet.try_reserve_one(&high).err().unwrap()
        };
        let update = index.wait_for_admission(1).unwrap();
        tablet.apply_admission_update(update);
        assert!(index.wait_for_admission(2).is_none());
        // The existing index retains the prefix. A late split must not
        // relocate the entire generation under exclusive transaction state.
        let retained = index.read().unwrap().slots().len();
        assert!(n as usize - retained <= 4096);
        let low = tablet.read_key(&0_u32.to_be_bytes());
        let (_, inserted, pin) = tablet.try_reserve_one(&high).ok().unwrap();
        assert!(inserted);
        drop(low);
        // A single-key reservation in a split range pins the entire generation.
        assert!(tablet.freeze(|| Some(1)).is_err());
        drop(pin);
        let mut cursor = tablet.freeze(|| Some(1)).unwrap().unwrap();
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
fn batch_prefixes_follow_each_generations_boundaries_and_allow_unrelated_writes() {
    let mut tablet = Tablet::<u16>::default();
    for offset in [0_u16, 8] {
        {
            let mut rows = tablet.write_active();
            for n in offset..offset + 2048 {
                rows.reserve_prepared(n.to_be_bytes().into(), n + offset);
            }
        }
        let index = tablet.sources().last().unwrap().clone();
        let update = index.wait_for_admission(1).unwrap();
        tablet.apply_admission_update(update);
        if offset == 0 {
            drop(tablet.freeze(|| Some(1)).unwrap());
        }
    }

    let inputs = [127_u16, 128, 128, 135, 136, 135, 0, 2055, 2056].map(u16::to_be_bytes);
    let keys = inputs.each_ref().map(|key| key.as_slice());
    // Duplicate lower bounds belong to the same prefix. The active partition
    // ends at 136 inside a frozen partition.
    assert_eq!(tablet.read_key_prefix(&keys[1..]).unwrap().1, 3);
    let mut remaining = keys.as_slice();
    let mut values = Vec::new();
    while let Some((read, count)) = tablet.read_key_prefix(remaining) {
        assert!(tablet.try_reserve_one(&1024_u16.to_be_bytes()).is_ok());
        let (run, rest) = remaining.split_at(count);
        for key in run {
            values.push(read.lookup(key).copied().collect::<Vec<_>>());
        }
        remaining = rest;
    }
    assert_eq!(
        values,
        [
            vec![135, 127],
            vec![136, 128],
            vec![136, 128],
            vec![143, 135],
            vec![144, 136],
            vec![143, 135],
            vec![0],
            vec![2063],
            vec![],
        ]
    );
}

#[test]
fn competing_reservations_after_a_read_share_one_slot_and_pin_the_generation() {
    use std::sync::{Arc, Barrier};

    let mut tablet = Tablet::<Arc<u32>>::default();
    let key = b"contended";
    let read = tablet.read_key(key);
    let ready = Barrier::new(9);
    let reservations = std::thread::scope(|scope| {
        let jobs = (0..8)
            .map(|id| {
                let tablet = &tablet;
                let ready = &ready;
                scope.spawn(move || {
                    let blocked = tablet.try_reserve_one(key);
                    ready.wait();
                    let mut index = blocked.err().expect("reader still holds this partition");
                    loop {
                        drop(index.wait_for_admission(id));
                        match tablet.try_reserve_one(key) {
                            Ok(reservation) => return reservation,
                            Err(busy) => index = busy,
                        }
                    }
                })
            })
            .collect::<Vec<_>>();
        ready.wait();
        assert!(read.lookup(key).next().is_none());
        drop(read);
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(reservations.iter().filter(|(_, new, _)| *new).count(), 1);
    {
        let read = tablet.read_key(key);
        let stored = read.lookup(key).next().unwrap();
        assert!(reservations
            .iter()
            .all(|(row, _, _)| Arc::ptr_eq(row, stored)));
    }
    assert!(tablet.freeze(|| unreachable!()).is_err());
    drop(reservations);
    assert!(tablet.freeze(|| None).unwrap().is_some());
}

#[test]
fn suspended_reclamation_protects_the_layout_until_the_last_batch() {
    let mut tablet = Tablet::<usize>::default();
    for i in 0..4096u16 {
        tablet
            .write_active()
            .reserve_prepared(i.to_be_bytes().into(), i as usize);
    }
    let index = tablet.sources().next().unwrap().clone();
    let request = index.wait_for_admission(1).unwrap();
    let mut cursor = tablet.reclaim_cursor().unwrap();
    tablet.apply_admission_update(request);
    assert!(index.wait_for_admission(2).is_none());
    let mut seen = vec![false; 4096];
    while !cursor.is_done() {
        let mut batch = memtable::ReclaimBatch::default();
        let guard = cursor.visit(&mut batch, 31.try_into().unwrap(), |key, value| {
            assert_eq!(key, (*value as u16).to_be_bytes());
            assert!(!std::mem::replace(&mut seen[*value], true));
            (1, *value % 3 == 0)
        });
        assert!(tablet.try_reserve_one(&[0, 0]).is_err());
        drop(guard);
        assert!(!batch.emptied());
    }
    assert!(seen.iter().all(|v| *v));
    let cancelled = tablet.reclaim_cursor().unwrap();
    assert!(index.wait_for_admission(3).is_none());
    drop(cancelled);
    let update = index.wait_for_admission(4).unwrap();
    tablet.apply_admission_update(update);
    let low = tablet.read_key(&[0, 1]);
    assert!(tablet.try_reserve_one(&[15, 254]).is_ok());
    drop(low);
    for i in 0..4096u16 {
        let key = i.to_be_bytes();
        let rows = tablet.read_key(&key);
        assert_eq!(
            rows.lookup(&key).next().copied(),
            (i % 3 != 0).then_some(i as usize)
        );
    }
}

#[test]
fn reclaim_releases_the_index_before_destroying_removed_values() {
    use std::sync::Arc;

    let tablet = Tablet::<Arc<usize>>::default();
    let value = Arc::new(7);
    let weak = Arc::downgrade(&value);
    tablet
        .write_active()
        .reserve_prepared(b"k".as_slice().into(), value);
    let mut cursor = tablet.reclaim_cursor().unwrap();
    let mut batch = memtable::ReclaimBatch::default();
    {
        let _guard = cursor.visit(&mut batch, 1.try_into().unwrap(), |key, _| {
            assert_eq!(key, b"k");
            (1, true)
        });
        assert!(tablet.try_reserve_one(b"k").is_err());
    }
    assert!(cursor.is_done());
    assert!(batch.emptied());
    assert_eq!(tablet.read().lookup(b"k").count(), 0);
    assert!(weak.upgrade().is_some());
    let (_, inserted, _pin) = tablet.try_reserve_one(b"k").ok().unwrap();
    assert!(inserted);
    drop(batch);
    assert!(weak.upgrade().is_none());
    assert_eq!(tablet.read().lookup(b"k").count(), 1);
}

#[test]
fn point_reads_can_finish_while_an_older_partition_is_being_reclaimed() {
    let mut tablet = Tablet::<usize>::default();
    for (i, key) in [b"a", b"b", b"c"].into_iter().enumerate() {
        tablet.write_active().reserve_prepared(key.as_slice().into(), i);
        if i < 2 {
            drop(tablet.freeze(|| None).unwrap());
        }
    }
    let oldest = tablet.older().next().unwrap();
    std::thread::scope(|scope| {
        let busy = oldest.reclaim();
        let (send, receive) = std::sync::mpsc::channel();
        let tablet = &tablet;
        scope.spawn(move || {
            let latest = tablet.read_key(b"c").lookup(b"c").next().copied();
            let keys: [&[u8]; 3] = [b"b", b"b", b"c"];
            let (read, len) = tablet.read_key_prefix(&keys).unwrap();
            let mut indexes = read.ordered_lookups();
            let batch = keys.map(|key| indexes.iter_mut().find_map(|i| i.probe(key)).copied());
            let _ = send.send((latest, len, batch));
        });
        let result = receive.recv_timeout(Duration::from_secs(3));
        drop(busy);
        assert_eq!(result.unwrap(), (Some(2), 3, [Some(1), Some(1), Some(2)]));
    });
}

#[test]
fn published_history_survives_rotation_and_paged_reclamation() {
    use std::ops::Bound::{Included, Unbounded};

    let mut tablet = Tablet::<usize>::default();
    for n in 0..1024usize {
        tablet.write_active().reserve_prepared(n.to_be_bytes().into(), n);
    }
    drop(tablet.freeze(|| None).unwrap());
    for n in 0..1024usize {
        tablet.publish_prefix(n.to_be_bytes().as_slice().into(), 1, std::convert::identity, |target, source| *target = source);
    }
    tablet.prune();
    assert_eq!(tablet.frozen_count(), 0);
    {
        let read = tablet.read();
        let first = 512usize.to_be_bytes();
        assert!(read.range((Included(&first), Unbounded), true)
            .map(|(_, versions)| *versions[0]).eq((512..1024).rev()));
    }
    let key = 511usize.to_be_bytes();
    tablet.write_active().reserve_prepared(key.into(), 2048);
    let mut export = tablet.freeze(|| None).unwrap().unwrap();
    let page = export.page(10).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(&page[0].1[..], &[511, 2048]);
    drop(export);
    let mut cursor = tablet.reclaim_cursor().unwrap();
    let mut seen = vec![false; 1024];
    while !cursor.is_done() {
        let mut batch = memtable::ReclaimBatch::default();
        let _guard = cursor.visit(&mut batch, 23.try_into().unwrap(), |key, value| {
            if *value != 2048 {
                assert_eq!(key, value.to_be_bytes());
                assert!(!std::mem::replace(&mut seen[*value], true));
            }
            (1, *value % 2 == 0)
        });
    }
    assert!(seen.iter().all(|&v| v));
    assert!(tablet.read().range((Unbounded, Unbounded), false)
        .map(|(_, versions)| *versions[0]).eq((1..1024).step_by(2)));
}
