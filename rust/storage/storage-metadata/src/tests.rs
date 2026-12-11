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

use super::*;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "physical-metadata-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn interrupted_publication_keeps_the_old_root_and_the_next_commit_can_retry() {
    let dir = Directory::new();
    assert!(Store::open_existing(&dir.0).is_err());
    let store = Store::open(&dir.0).unwrap();
    let mut initial = store.begin().unwrap();
    initial.put(b"root", b"old").unwrap();
    initial.put(b"manifest", b"old table set").unwrap();
    initial.commit().unwrap();
    let obstacle = dir.0.join("metadata.tmp");
    fs::create_dir(&obstacle).unwrap();
    let mut next = store.begin().unwrap();
    next.put(b"root", b"new").unwrap();
    next.delete(b"manifest").unwrap();
    assert!(next.commit().is_err());
    assert!(matches!(store.check_health(), Err(Error::Poisoned)));
    drop(store);

    fs::remove_dir(obstacle).unwrap();
    let store = Store::open_existing(&dir.0).unwrap();
    assert_eq!(store.get(b"root").unwrap().as_deref(), Some(&b"old"[..]));
    assert_eq!(
        store.get(b"manifest").unwrap().as_deref(),
        Some(&b"old table set"[..])
    );
    let mut retry = store.begin().unwrap();
    retry.put(b"root", b"new").unwrap();
    retry.delete(b"manifest").unwrap();
    retry.commit().unwrap();
    drop(store);
    let store = Store::open_existing(&dir.0).unwrap();
    assert_eq!(store.get(b"root").unwrap().as_deref(), Some(&b"new"[..]));
    assert_eq!(store.get(b"manifest").unwrap(), None);
    drop(store);
    fs::remove_file(dir.0.join("manifest")).unwrap();
    assert!(Store::open(&dir.0).is_err());
}

#[test]
fn compaction_keeps_pinned_roots_and_reopens_the_latest_large_batch() {
    let dir = Directory::new();
    let store = Store::open(&dir.0).unwrap();
    let previous = vec![1; 1024 * 1024];
    let replacement = vec![2; 1024 * 1024];
    let mut old = store.begin().unwrap();
    old.put(b"root", &previous).unwrap();
    old.commit().unwrap();
    let pinned = store.snapshot().unwrap();

    let mut large = store.begin().unwrap();
    for id in 0..17 {
        large.put(&[id], &replacement).unwrap();
    }
    large.commit().unwrap();
    // Remove the large entries, triggering file compaction.
    let mut update = store.begin().unwrap();
    for id in 0..17 {
        update.delete(&[id]).unwrap();
    }
    update.put(b"root", &replacement).unwrap();
    update.commit().unwrap();
    let disk_bytes: u64 = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    assert!(disk_bytes < 2 * 1024 * 1024);
    assert_eq!(
        pinned.get(b"root").unwrap().as_deref(),
        Some(previous.as_slice())
    );
    assert_eq!(pinned.get(&[0]).unwrap(), None);
    drop(store);
    assert!(matches!(Store::open_existing(&dir.0), Err(Error::Busy)));
    drop(pinned);

    let store = Store::open_existing(&dir.0).unwrap();
    assert_eq!(
        store.get(b"root").unwrap().as_deref(),
        Some(replacement.as_slice())
    );
    assert_eq!(
        store
            .snapshot()
            .unwrap()
            .scan(Range::all())
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn committed_reads_and_writes_are_validated_under_the_publication_lock() {
    let dir = Directory::new();
    let store = Store::open(&dir.0).unwrap();
    let mut before = store.begin().unwrap();
    assert!(before.get(b"a").unwrap().is_none());
    let mut concurrent = store.begin().unwrap();
    concurrent.put(b"a", b"one").unwrap();
    concurrent.commit().unwrap();
    before.put(b"b", b"depends on a").unwrap();
    assert!(matches!(before.commit(), Err(Error::Conflict)));
    let mut first = store.begin().unwrap();
    let mut second = store.begin().unwrap();
    first.put(b"x", b"one").unwrap();
    second.put(b"y", b"two").unwrap();
    first.commit().unwrap();
    second.commit().unwrap();
    assert_eq!(store.get(b"y").unwrap().as_deref(), Some(&b"two"[..]));
    assert_eq!(store.get(b"b").unwrap(), None);
}

#[test]
fn corrupted_selected_records_cannot_recover_a_different_value() {
    let dir = Directory::new();
    let store = Store::open(&dir.0).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(b"root", b"selected root").unwrap();
    tx.commit().unwrap();
    drop(store);
    let records = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("metadata-records-")
        })
        .unwrap();
    let mut damaged = fs::read(&records).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&records, damaged).unwrap();
    assert!(matches!(
        Store::open_existing(&dir.0),
        Err(Error::Corrupt(_))
    ));
}
