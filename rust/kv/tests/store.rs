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

use kv::{
    CommitInfo, Error, KVStore, Range, Record, Result, Snapshot, MAX_KEY_SIZE, MAX_VALUE_SIZE,
};
use std::{io, ops::Bound, process::Command, sync::mpsc, thread, time::Duration};
use tempfile::tempdir;

fn write(store: &KVStore, key: &[u8], value: &[u8]) -> CommitInfo {
    let mut transaction = store.begin().unwrap();
    transaction.put(key, value).unwrap();
    transaction.commit().unwrap()
}

fn rows(snapshot: &Snapshot, range: Range) -> Vec<Record> {
    snapshot
        .scan(range)
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn read_modify_write_rollback_and_restart() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    assert_eq!(store.get(b"counter").unwrap(), None);
    let original = store.snapshot().unwrap();
    let mut transaction = store.begin().unwrap();
    transaction.put(b"counter", b"7").unwrap();
    assert_eq!(transaction.get(b"counter").unwrap().unwrap(), b"7");
    transaction.put(b"counter", b"8").unwrap();
    transaction.put(b"other", b"value").unwrap();
    let pending = transaction
        .scan(Range::all())
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        pending,
        [
            (b"counter".to_vec(), b"8".to_vec()),
            (b"other".to_vec(), b"value".to_vec()),
        ]
    );
    assert_eq!(store.get(b"counter").unwrap(), None);
    transaction.commit().unwrap();
    assert_eq!(original.get(b"counter").unwrap(), None);
    let mut transaction = store.begin().unwrap();
    assert!(transaction.delete(b"counter").unwrap());
    assert!(!transaction.delete(b"missing").unwrap());
    transaction.put(b"other", b"uncommitted").unwrap();
    transaction.rollback();
    assert_eq!(store.get(b"counter").unwrap().unwrap(), b"8");
    drop(original);
    drop(store);
    let store = KVStore::open(directory.path()).unwrap();
    assert_eq!(store.get(b"counter").unwrap().unwrap(), b"8");
    assert_eq!(store.get(b"other").unwrap().unwrap(), b"value");
}

#[test]
fn binary_keys_empty_values_and_scan_bounds() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    let keys: &[&[u8]] = &[
        b"",
        b"\0",
        b"a",
        b"a\0",
        b"aa",
        b"b",
        b"\xff",
        b"\xff\xff",
        b"\xff\xff\0",
    ];
    let mut transaction = store.begin().unwrap();
    for key in keys {
        transaction.put(key, b"").unwrap();
    }
    transaction.commit().unwrap();
    let snapshot = store.snapshot().unwrap();
    assert_eq!(
        rows(&snapshot, Range::all())
            .iter()
            .map(|(key, _)| key.as_slice())
            .collect::<Vec<_>>(),
        keys
    );
    assert_eq!(snapshot.get(b"").unwrap(), Some(Vec::new()));
    assert_eq!(snapshot.get(b"missing").unwrap(), None);
    assert_eq!(rows(&snapshot, Range::prefix(b"a")).len(), 3);
    assert_eq!(rows(&snapshot, Range::prefix(b"\xff\xff")).len(), 2);
    assert_eq!(rows(&snapshot, Range::prefix(b"")).len(), keys.len());
    assert_eq!(
        rows(
            &snapshot,
            Range {
                start: Bound::Excluded(b"a".to_vec()),
                end: Bound::Included(b"aa".to_vec())
            }
        )
        .len(),
        2
    );
    assert!(rows(
        &snapshot,
        Range {
            start: Bound::Included(b"b".to_vec()),
            end: Bound::Excluded(b"a".to_vec())
        }
    )
    .is_empty());
}

#[test]
fn fixed_projections_preserve_merged_order_and_visibility() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    let big = vec![0x77; 512 * 1024];
    let mut tx = store.begin().unwrap();
    for key in [b"a", b"b", b"c", b"e"] {
        tx.put(key, &big).unwrap();
    }
    tx.commit().unwrap();
    let before = store.snapshot().unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(b"b", b"new b").unwrap();
    assert!(tx.delete(b"c").unwrap());
    tx.put(b"d", b"new d").unwrap();
    tx.commit().unwrap();
    let snapshot = store.snapshot().unwrap();
    assert_eq!(before.get(b"c").unwrap().as_ref(), Some(&big));
    assert_eq!(before.get(b"d").unwrap(), None);
    let keys = snapshot
        .scan_keys(Range::all())
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert_eq!(keys, [b"a", b"b", b"d", b"e"]);
    let values = snapshot
        .scan_values(Range::all())
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        values,
        [big.clone(), b"new b".to_vec(), b"new d".to_vec(), big]
    );
    assert_eq!(
        rows(&snapshot, Range::all()),
        keys.into_iter().zip(values).collect::<Vec<_>>()
    );
}

#[test]
fn limits_abort_the_whole_transaction() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    write(&store, b"existing", b"old");
    let snapshot = store.snapshot().unwrap();
    let mut transaction = store.begin().unwrap();
    transaction.put(b"existing", b"new").unwrap();
    assert!(matches!(
        transaction.put(b"too-large", &vec![9; MAX_VALUE_SIZE + 1]),
        Err(Error::ValueTooLarge)
    ));
    assert!(matches!(
        transaction.commit(),
        Err(Error::TransactionAborted)
    ));
    assert_eq!(snapshot.get(b"existing").unwrap().unwrap(), b"old");
    drop(snapshot);
    assert_eq!(store.get(b"existing").unwrap().unwrap(), b"old");
    write(&store, b"existing", b"accepted");
    let mut transaction = store.begin().unwrap();
    assert!(matches!(
        transaction.put(&vec![0; MAX_KEY_SIZE + 1], b"v"),
        Err(Error::KeyTooLarge)
    ));
    drop(transaction);
    assert_eq!(store.get(b"existing").unwrap().unwrap(), b"accepted");
}

#[test]
fn maximum_key_and_value_survive_reopen() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    let key = vec![0; MAX_KEY_SIZE];
    let value = vec![17; MAX_VALUE_SIZE];
    // The key and value together exceed 16 MiB in a single default transaction.
    write(&store, &key, &value);
    drop(store);
    let store = KVStore::open_existing(directory.path()).unwrap();
    assert_eq!(store.get(&key).unwrap().as_deref(), Some(&value[..]));
    let mut tx = store.begin().unwrap();
    assert!(matches!(
        tx.put(b"oversized", &vec![0; MAX_VALUE_SIZE + 1]),
        Err(Error::ValueTooLarge)
    ));
    assert!(matches!(tx.commit(), Err(Error::TransactionAborted)));
}

#[test]
fn handles_keep_exclusive_ownership_until_last_snapshot_drops() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert!(matches!(KVStore::open(directory.path()), Err(Error::Busy)));
    drop(store);
    assert!(matches!(KVStore::open(directory.path()), Err(Error::Busy)));
    assert!(snapshot.get(b"k").unwrap().is_none());
    drop(snapshot);
    drop(KVStore::open(directory.path()).unwrap());
}

#[test]
fn conflicting_updates_cannot_overwrite_each_other() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    write(&store, b"counter", b"0");

    let mut stale = store.begin().unwrap();
    assert_eq!(stale.get(b"counter").unwrap().unwrap(), b"0");
    write(&store, b"counter", b"1");
    let result = stale
        .put(b"counter", b"lost update")
        .and_then(|()| stale.commit().map(|_| ()));
    assert!(matches!(result, Err(Error::Conflict)));

    let mut first = store.begin().unwrap();
    first.put(b"counter", b"2").unwrap();
    let mut second = store.begin().unwrap();
    let result = second
        .put(b"counter", b"3")
        .and_then(|()| second.commit().map(|_| ()));
    assert!(matches!(result, Err(Error::Conflict)));
    first.commit().unwrap();
    assert_eq!(store.get(b"counter").unwrap().unwrap(), b"2");
}

#[test]
fn idle_writer_does_not_hold_up_an_independent_commit() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    let mut held = store.begin().unwrap();
    held.put(b"held", b"uncommitted").unwrap();

    let other = store.clone();
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut tx = other.begin().unwrap();
        assert_eq!(tx.get(b"held").unwrap(), None);
        tx.put(b"independent", b"committed").unwrap();
        tx.commit().unwrap();
        done.send(()).unwrap();
    });
    // Release the held writer even when the timeout fires.
    let progressed = result.recv_timeout(Duration::from_secs(10)).is_ok();
    assert_eq!(store.get(b"held").unwrap(), None);
    held.rollback();
    worker.join().unwrap();
    assert!(progressed, "an unrelated commit waited for the held writer");
    drop(store);
    let reopened = KVStore::open_existing(directory.path()).unwrap();
    assert_eq!(reopened.get(b"independent").unwrap().unwrap(), b"committed");
    assert_eq!(reopened.get(b"held").unwrap(), None);
}

#[test]
fn simultaneous_transactions_on_the_same_counter_preserve_increments() {
    let directory = tempdir().unwrap();
    let store = KVStore::open(directory.path()).unwrap();
    write(&store, b"counter", &0u64.to_le_bytes());
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                for _ in 0..16 {
                    loop {
                        let mut tx = store.begin().unwrap();
                        let bytes = tx.get(b"counter").unwrap().unwrap();
                        let old = u64::from_le_bytes(bytes.try_into().unwrap());
                        let result = tx
                            .put(b"counter", &(old + 1).to_le_bytes())
                            .and_then(|()| tx.commit());
                        match result {
                            Ok(_) => break,
                            Err(Error::Conflict) => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "counter stopped progressing"
                                );
                                thread::yield_now();
                            }
                            Err(error) => panic!("{error}"),
                        }
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(store.get(b"counter").unwrap().unwrap(), 64u64.to_le_bytes());
}

#[test]
fn restricted_handles_preserve_key_families_on_both_backends() {
    fn exercise(raw: kv_api::Store) {
        use kv_api::Error::{Conflict, OutOfRange};

        let other = b"another-component/state";
        let mut seed = raw.begin().unwrap();
        seed.put(other, b"original").unwrap();
        seed.put(&[u8::MAX], b"high").unwrap();
        seed.commit().unwrap();

        // The final byte prefix has no finite upper bound.
        {
            let high = raw.clone().restrict_families(u8::MAX);
            let view = high.snapshot().unwrap();
            let mut keys = view.scan_keys(Range::prefix(&[u8::MAX])).unwrap();
            assert_eq!(keys.next().unwrap().unwrap(), [u8::MAX]);
            assert!(keys.next().is_none());
        }

        const LAST: u8 = 21;
        let metadata = raw.clone().restrict_families(LAST);
        let upgraded = metadata.downgrade().upgrade().unwrap();
        assert!(matches!(upgraded.restrict_families(255).get(other), Err(OutOfRange)));
        let last = [LAST, 0xff];
        let mut tx = metadata.begin().unwrap();
        tx.put(&last, b"decision").unwrap();
        tx.commit().unwrap();
        let before = metadata.snapshot().unwrap();
        let keys = before.scan_keys(Range::prefix(&last[..1])).unwrap()
            .collect::<kv_api::Result<Vec<_>>>().unwrap();
        assert_eq!(keys, [last]);
        assert!(matches!(before.get(&[]), Err(OutOfRange)));
        assert!(matches!(before.scan(Range::all()), Err(OutOfRange)));
        // Only the exclusive upper bound immediately after the last prefix is valid.
        for end in [
            Bound::Included(vec![LAST + 1]),
            Bound::Excluded(vec![LAST + 1, 0]),
            Bound::Included(other.to_vec()),
            Bound::Unbounded,
        ] {
            let range = Range { start: Bound::Included(last.to_vec()), end };
            assert!(matches!(before.scan_keys(range), Err(OutOfRange)));
        }
        let narrower = metadata.clone().restrict_families(LAST - 1);
        assert!(matches!(narrower.get(&last), Err(OutOfRange)));
        assert!(matches!(before.get(other), Err(OutOfRange)));

        let mut tx = metadata.begin().unwrap();
        assert!(matches!(tx.get(other), Err(OutOfRange)));
        assert!(matches!(tx.put(other, b"wrong"), Err(OutOfRange)));
        assert!(matches!(tx.erase(other), Err(OutOfRange)));
        assert!(matches!(tx.delete(other), Err(OutOfRange)));
        drop(tx);
        assert_eq!(raw.get(other).unwrap().as_deref(), Some(b"original".as_slice()));

        let mut stale = metadata.begin().unwrap();
        assert_eq!(stale.get(&last).unwrap().unwrap(), b"decision");
        let mut update = metadata.begin().unwrap();
        update.put(&last, b"changed").unwrap();
        update.commit().unwrap();
        let result = stale.erase(&last).and_then(|()| stale.commit());
        assert!(matches!(result, Err(Conflict)));
        assert_eq!(before.get(&last).unwrap().unwrap(), b"decision");
        assert_eq!(raw.get(&last).unwrap().unwrap(), b"changed");

        let weak = metadata.downgrade();
        drop((before, narrower, metadata, raw));
        assert!(weak.upgrade().is_none());
    }

    let files = tempdir().unwrap();
    exercise(kv_api::Store::new(kv::FileKV::open(files.path(), true).unwrap()));
    let directory = tempdir().unwrap();
    exercise(kv_api::Store::new(KVStore::open(directory.path()).unwrap()));
}

#[test]
fn both_backends_preserve_atomic_changes_snapshots_and_conflicts() {
    fn exercise(open: impl Fn(bool) -> kv_api::Store) {
        let store = open(true);
        let mut initial = store.begin().unwrap();
        initial.put(b"record", b"original").unwrap();
        initial.commit().unwrap();

        let mut stale = store.begin().unwrap();
        assert_eq!(stale.get(b"record").unwrap().unwrap(), b"original");
        let mut writer = store.begin().unwrap();
        writer.put(b"record", b"new").unwrap();
        writer.commit().unwrap();
        let result = stale.erase(b"record").and_then(|()| stale.commit());
        assert!(matches!(result, Err(kv_api::Error::Conflict)));

        let old = store.snapshot().unwrap();
        let mut tx = store.begin().unwrap();
        tx.erase(b"record").unwrap();
        tx.put(b"head", b"selected").unwrap();
        tx.commit().unwrap();
        assert_eq!(old.get(b"record").unwrap().unwrap(), b"new");
        assert_eq!(old.get(b"head").unwrap(), None);
        assert_eq!(store.get(b"record").unwrap(), None);
        drop(old);
        drop(store);

        let reopened = open(false);
        let snapshot = reopened.snapshot().unwrap();
        let rows = snapshot.scan(Range::all()).unwrap()
            .collect::<kv_api::Result<Vec<_>>>().unwrap();
        assert_eq!(rows, vec![(b"head".to_vec(), b"selected".to_vec())]);
    }

    let files = tempdir().unwrap();
    exercise(|create| kv_api::Store::new(kv::FileKV::open(files.path(), create).unwrap()));

    let directory = tempdir().unwrap();
    exercise(|create| {
        let store = if create {
            KVStore::open(directory.path())
        } else {
            KVStore::open_existing(directory.path())
        };
        kv_api::Store::new(store.unwrap())
    });
}

#[test]
fn abrupt_exit_recovers_acknowledged_transactions_and_discards_unfinished_ones() {
    if let Some(directory) = std::env::var_os("KV_TEST_INTERRUPTED_WRITER") {
        interrupted_writer(directory);
    }
    use std::io::BufRead;
    use std::process::Stdio;
    for cut in ["before", "during", "after"] {
        let directory = tempdir().unwrap();
        let store = KVStore::open(directory.path()).unwrap();
        let mut tx = store.begin().unwrap();
        for key in [b"left".as_slice(), b"right"] {
            tx.put(key, &vec![1; 65_537]).unwrap();
        }
        tx.commit().unwrap();
        drop(store);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "abrupt_exit_recovers_acknowledged_transactions_and_discards_unfinished_ones",
                "--nocapture",
            ])
            .env("KV_TEST_INTERRUPTED_WRITER", directory.path())
            .env("KV_TEST_COMMIT_PAIR", cut);
        if cut == "during" {
            let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
            let mut lines = io::BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(lines.any(|line| line.unwrap().ends_with("ready to commit")));
            child.kill().unwrap();
            assert!(!child.wait().unwrap().success());
        } else {
            let output = command.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(91),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let store = KVStore::open_existing(directory.path()).unwrap();
        let snap = store.snapshot().unwrap();
        assert_eq!(snap.get(b"unfinished").unwrap(), None);
        let left = snap.get(b"left").unwrap().unwrap();
        assert_eq!(
            snap.get(b"right").unwrap().as_deref(),
            Some(left.as_slice())
        );
        match cut {
            "before" => assert_eq!(left, vec![1; 65_537]),
            "after" => assert_eq!(left, vec![2; 65_537]),
            _ => assert!(left == vec![1; 65_537] || left == vec![2; 65_537]),
        }
    }
}

fn interrupted_writer(directory: std::ffi::OsString) -> ! {
    let store = KVStore::open_existing(directory).unwrap();
    let mut held = store.begin().unwrap();
    held.put(b"unfinished", &vec![5; 128 * 1024]).unwrap();
    let mut pair = store.begin().unwrap();
    for key in [b"left".as_slice(), b"right"] {
        pair.put(key, &vec![2; 65_537]).unwrap();
    }
    let cut = std::env::var("KV_TEST_COMMIT_PAIR").unwrap();
    if cut == "during" {
        use std::io::Write;
        println!("ready to commit");
        std::io::stdout().flush().unwrap();
    }
    if cut != "before" {
        pair.commit().unwrap();
    }
    if cut == "during" {
        // The parent kills this process while commit is running or after it
        // finishes. A clean exit here would fail to exercise process death.
        thread::sleep(Duration::from_secs(30));
    }
    std::process::exit(91);
}

// Only the child receives the file size limit. Let it exit with the limit
// still in force so the parent retries against exactly the state left on disk.
#[cfg(target_os = "linux")]
#[test]
fn failed_creation_can_be_retried_in_the_same_directory() {
    const ROOT: &str = "KV_CREATION_LIMIT_CHILD";
    if let Some(root) = std::env::var_os(ROOT) {
        let limit = libc::rlimit {
            rlim_cur: 4096,
            rlim_max: 4096,
        };
        // SAFETY: this isolated process owns its signal disposition and resource
        // limits, and the limit remains valid for the duration of the call.
        unsafe {
            assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        assert!(KVStore::open(root).is_err());
        std::process::exit(42);
    }
    let dir = tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "failed_creation_can_be_retried_in_the_same_directory",
        ])
        .env(ROOT, dir.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(42),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let store = KVStore::open(dir.path()).unwrap();
    write(&store, b"after", b"retry");
    drop(store);
    let store = KVStore::open_existing(dir.path()).unwrap();
    assert_eq!(store.get(b"after").unwrap().unwrap(), b"retry");
}
