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
    collections::BTreeMap,
    fs, io,
    ops::Bound,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "kv-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(store: &Store, key: &[u8], value: &[u8]) -> CommitInfo {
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
    let directory = Directory::new();
    let store = directory.open();
    assert_eq!(store.get(b"counter").unwrap(), None);
    let original = store.snapshot().unwrap();
    let mut transaction = store.begin().unwrap();
    transaction.put(b"counter", b"7").unwrap();
    assert_eq!(transaction.get(b"counter").unwrap().unwrap(), b"7");
    transaction.put(b"counter", b"8").unwrap();
    transaction.put(b"other", b"value").unwrap();
    assert_eq!(transaction.scan(Range::all()).unwrap().count(), 2);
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
    let store = directory.open();
    assert_eq!(store.get(b"counter").unwrap().unwrap(), b"8");
    assert_eq!(store.get(b"other").unwrap().unwrap(), b"value");
    let info = store.begin().unwrap().commit().unwrap();
    assert_eq!(info.bytes_written, 0);
}

#[test]
fn binary_keys_empty_values_and_scan_bounds() {
    let directory = Directory::new();
    let store = directory.open();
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
    store.maintain().unwrap();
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
fn overflow_values_survive_replacement_deletion_and_restart() {
    let directory = Directory::new();
    let store = directory.open();
    for length in [1024, 4096, 65_537, 512 * 1024] {
        let value: Vec<_> = (0..length).map(|index| index as u8).collect();
        write(&store, b"large", &value);
        store.maintain().unwrap();
        assert_eq!(store.get(b"large").unwrap().unwrap(), value);
        let previous = store.snapshot().unwrap();
        write(&store, b"large", b"small");
        let mut cursor = previous.scan(Range::prefix(b"large")).unwrap();
        assert_eq!(cursor.next_key().unwrap().unwrap(), b"large");
        assert!(cursor.next_key().is_none());
        drop(cursor);
        assert_eq!(previous.get(b"large").unwrap().unwrap(), value);
        drop(previous);
    }
    let mut transaction = store.begin().unwrap();
    transaction.delete(b"large").unwrap();
    transaction.commit().unwrap();
    drop(store);
    assert_eq!(directory.open().get(b"large").unwrap(), None);
}

#[test]
fn long_keys_preserve_ranges_and_snapshots() {
    let directory = Directory::new();
    let store = directory.open();
    let prefix = vec![0x90; 100];
    let keys: Vec<_> = (0..96_u8)
        .map(|index| {
            let mut key = prefix.clone();
            key.push(index);
            key.resize(9000, 0xff);
            key
        })
        .collect();
    let mut records = vec![(prefix.clone(), b"prefix".to_vec())];
    records.extend(keys.iter().map(|key| (key.clone(), vec![2; 600])));
    let mut transaction = store.begin().unwrap();
    for (key, value) in records.iter().rev() {
        transaction.put(key, value).unwrap();
    }
    transaction.commit().unwrap();
    let before = store.snapshot().unwrap();
    assert_eq!(rows(&before, Range::all()), records);
    let range = Range {
        start: Bound::Excluded(keys[33].clone()),
        end: Bound::Included(keys[68].clone()),
    };
    let expected = records[35..70].to_vec();
    assert_eq!(rows(&before, range), expected);

    // The old snapshot still owns the view from before these deletions.
    let mut transaction = store.begin().unwrap();
    transaction.delete(&prefix).unwrap();
    for key in &keys[..51] {
        assert!(transaction.delete(key).unwrap());
    }
    transaction.put(&keys[51], b"changed").unwrap();
    transaction.commit().unwrap();
    assert_eq!(before.get(&keys[51]).unwrap(), Some(vec![2; 600]));
    assert_eq!(before.get(&keys[0]).unwrap(), Some(vec![2; 600]));
    drop(before);
    drop(store);
    let store = directory.open();
    assert_eq!(store.get(&keys[51]).unwrap(), Some(b"changed".to_vec()));
    assert_eq!(store.get(&keys[0]).unwrap(), None);
    let expected_keys = keys[51..].to_vec();
    let snapshot = store.snapshot().unwrap();
    let mut scan = snapshot.scan(Range::all()).unwrap();
    let mut found = Vec::new();
    while let Some(key) = scan.next_key() {
        found.push(key.unwrap());
    }
    assert_eq!(found, expected_keys);
}

#[test]
fn ordered_scans_and_snapshots_match_the_reference() {
    let directory = Directory::new();
    let store = directory.open();
    let mut reference = BTreeMap::new();
    let mut random = 37u64;
    for round in 0..32 {
        let previous = store.snapshot().unwrap();
        let previous_rows = rows(&previous, Range::all());
        let mut transaction = store.begin().unwrap();
        for index in 0..80 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let number = (random >> 32) % 600;
            let mut key = vec![b'k'; 64];
            key[..8].copy_from_slice(&number.to_be_bytes());
            if random & 3 == 0 {
                assert_eq!(
                    transaction.delete(&key).unwrap(),
                    reference.remove(&key).is_some()
                );
            } else {
                let value = vec![(round + index) as u8; 600];
                transaction.put(&key, &value).unwrap();
                reference.insert(key, value);
            }
        }
        transaction.commit().unwrap();
        if round % 4 == 0 {
            store.maintain().unwrap();
        }
        assert_eq!(rows(&previous, Range::all()), previous_rows);
        assert_eq!(
            rows(&store.snapshot().unwrap(), Range::all()),
            reference
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Vec<_>>()
        );
    }
    let mut transaction = store.begin().unwrap();
    for key in reference.keys() {
        assert!(transaction.delete(key).unwrap());
    }
    transaction.commit().unwrap();
    assert!(rows(&store.snapshot().unwrap(), Range::all()).is_empty());
    drop(store);
    assert!(rows(&directory.open().snapshot().unwrap(), Range::all()).is_empty());
}

#[test]
fn readers_never_observe_partial_transactions() {
    let directory = Directory::new();
    let store = directory.open();
    let mut transaction = store.begin().unwrap();
    transaction.put(b"a", b"0").unwrap();
    transaction.put(b"b", b"0").unwrap();
    transaction.commit().unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let writer = {
        let store = store.clone();
        let finished = Arc::clone(&finished);
        thread::spawn(move || {
            for number in 1..100 {
                let mut transaction = store.begin().unwrap();
                let value = number.to_string();
                transaction.put(b"a", value.as_bytes()).unwrap();
                thread::yield_now();
                transaction.put(b"b", value.as_bytes()).unwrap();
                transaction.commit().unwrap();
            }
            finished.store(true, Ordering::Release);
        })
    };
    let mut reads = 0;
    while !finished.load(Ordering::Acquire) || reads < 100 {
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.get(b"a").unwrap(), snapshot.get(b"b").unwrap());
        reads += 1;
    }
    writer.join().unwrap();
}

#[test]
fn limits_abort_the_whole_transaction() {
    let directory = Directory::new();
    let store = directory.open();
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
fn handles_keep_exclusive_ownership_until_last_snapshot_drops() {
    let directory = Directory::new();
    let store = directory.open();
    let snapshot = store.snapshot().unwrap();
    assert!(matches!(Store::open(&directory.0), Err(Error::Busy)));
    drop(store);
    assert!(matches!(Store::open(&directory.0), Err(Error::Busy)));
    assert!(snapshot.get(b"k").unwrap().is_none());
    drop(snapshot);
    drop(directory.open());
}

#[cfg(unix)]
#[test]
fn closing_store_releases_lock_while_a_child_waits_to_exec() {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::time::Duration;

    unsafe extern "C" {
        fn read(fd: i32, buffer: *mut std::ffi::c_void, length: usize) -> isize;
        fn write(fd: i32, buffer: *const std::ffi::c_void, length: usize) -> isize;
    }

    let directory = Directory::new();
    let store = directory.open();
    let (mut parent, child) = UnixStream::pair().unwrap();
    parent
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let process = thread::spawn(move || {
        let fd = child.as_raw_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "tests::interrupted_writer"]);
        unsafe {
            command.pre_exec(move || {
                // Use only async-signal-safe syscalls between fork and exec.
                let mut byte = 1_u8;
                if write(fd, (&byte as *const u8).cast(), 1) != 1
                    || read(fd, (&mut byte as *mut u8).cast(), 1) != 1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.output().unwrap()
    });
    let mut ready = [0];
    parent.read_exact(&mut ready).unwrap();
    // The child still has the inherited CLOEXEC descriptor at this point.
    drop(store);
    let reopened = Store::open(&directory.0);
    parent.write_all(&[1]).unwrap();
    assert!(process.join().unwrap().status.success());
    assert!(
        reopened.is_ok(),
        "lock retained by child: {:?}",
        reopened.err()
    );
}

#[test]
fn idle_writer_does_not_hold_up_an_independent_commit() {
    let directory = Directory::new();
    let store = directory.open();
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
    let reopened = directory.open();
    assert_eq!(reopened.get(b"independent").unwrap().unwrap(), b"committed");
    assert_eq!(reopened.get(b"held").unwrap(), None);
}

#[test]
fn conflicting_updates_cannot_overwrite_each_other() {
    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"counter", b"0");
    store.maintain().unwrap();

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
fn snapshots_keep_their_values_across_flush_and_compaction() {
    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"a", b"old");
    store.maintain().unwrap();
    let before = store.snapshot().unwrap();
    for n in 0..12u8 {
        let mut tx = store.begin().unwrap();
        tx.put(b"a", &[n]).unwrap();
        tx.put(&[b'b', n], b"new").unwrap();
        tx.commit().unwrap();
        store.maintain().unwrap();
    }
    // The old snapshot reads its original value after the roots change.
    assert!(store
        .runtime
        .tablets()
        .pin(DATASET)
        .unwrap()
        .coverage()
        .is_some());
    let copy = before.pin_same_root().unwrap();
    drop(before);
    assert_eq!(
        rows(&copy, Range::all()),
        [(b"a".to_vec(), b"old".to_vec())]
    );
    let mut tx = store.begin().unwrap();
    assert!(tx.delete(b"a").unwrap());
    assert!(tx.delete(&[b'b', 0]).unwrap());
    tx.put(b"", b"").unwrap();
    tx.commit().unwrap();
    let overlay = store.snapshot().unwrap();
    assert_eq!(overlay.get(b"a").unwrap(), None);
    assert_eq!(overlay.get(b"").unwrap(), Some(Vec::new()));
    let expected: Vec<_> = std::iter::once((Vec::new(), Vec::new()))
        .chain((1..12u8).map(|n| (vec![b'b', n], b"new".to_vec())))
        .collect();
    assert_eq!(rows(&overlay, Range::all()), expected);
    store.maintain().unwrap();
    assert_eq!(
        rows(&copy, Range::all()),
        [(b"a".to_vec(), b"old".to_vec())]
    );
    drop((copy, overlay, store));
    assert_eq!(
        rows(&directory.open().snapshot().unwrap(), Range::all()),
        expected
    );
}

#[test]
fn missing_store_does_not_create_data() {
    let directory = Directory::new();
    assert!(Store::open_existing(&directory.0).is_err());
    assert!(!directory.0.exists());
}

#[test]
fn maximum_key_and_value_survive_checkpoint_and_reopen() {
    let directory = Directory::new();
    let open = || directory.open();
    let store = open();
    // A zero byte occupies two bytes in an encoded SSTable key.
    let key = vec![0; MAX_KEY_SIZE];
    let value = vec![17; MAX_VALUE_SIZE];
    // The key and value together exceed 16 MiB in a single default transaction.
    write(&store, &key, &value);
    store.maintain().unwrap();
    drop(store);
    let store = open();
    assert_eq!(store.get(&key).unwrap().as_deref(), Some(&value[..]));
    let mut tx = store.begin().unwrap();
    assert!(matches!(
        tx.put(b"oversized", &vec![0; MAX_VALUE_SIZE + 1]),
        Err(Error::ValueTooLarge)
    ));
    assert!(matches!(tx.commit(), Err(Error::TransactionAborted)));
}

#[test]
fn interrupted_writer() {
    let Some(directory) = std::env::var_os("KV_TEST_INTERRUPTED_WRITER") else {
        return;
    };
    let store = Store::open_existing(directory).unwrap();
    let mut held = store.begin().unwrap();
    held.put(b"unfinished", &vec![5; 128 * 1024]).unwrap();
    store.maintain().unwrap();
    assert!(store
        .runtime
        .tablets()
        .pin(DATASET)
        .unwrap()
        .coverage()
        .is_some());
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

#[test]
fn abrupt_exit_recovers_acknowledged_transactions_and_discards_unfinished_ones() {
    use std::io::BufRead;
    use std::process::Stdio;
    for cut in ["before", "during", "after"] {
        let directory = Directory::new();
        let store = directory.open();
        let mut tx = store.begin().unwrap();
        for key in [b"left".as_slice(), b"right"] {
            tx.put(key, &vec![1; 65_537]).unwrap();
        }
        tx.commit().unwrap();
        store.maintain().unwrap();
        drop(store);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::interrupted_writer", "--nocapture"])
            .env("KV_TEST_INTERRUPTED_WRITER", &directory.0)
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
        let store = Store::open_existing(&directory.0).unwrap();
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

#[test]
fn stale_point_and_range_reads_cannot_commit_dependent_writes() {
    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"limit", b"old");
    write(&store, b"removed", b"old");
    store.maintain().unwrap();

    let point = store.begin().unwrap();
    assert_eq!(point.get(b"limit").unwrap().unwrap(), b"old");
    let removed = store.begin().unwrap();
    assert_eq!(removed.get(b"removed").unwrap().unwrap(), b"old");
    let mut independent = store.begin().unwrap();
    assert_eq!(independent.get(b"unrelated").unwrap(), None);
    let range = store.begin().unwrap();
    assert!(range
        .scan(Range::prefix(b"pending/"))
        .unwrap()
        .next()
        .is_none());

    let mut other = store.begin().unwrap();
    other.put(b"limit", b"old").unwrap(); // Rewriting the same value still conflicts.
    assert!(other.delete(b"removed").unwrap());
    other.put(b"pending/one", &vec![0x42; 128 * 1024]).unwrap();
    // Publish the undecided writes to disk before the original readers validate.
    store.maintain().unwrap();
    other.commit().unwrap();
    store.maintain().unwrap();
    assert_eq!(point.get(b"limit").unwrap().unwrap(), b"old");
    assert!(range
        .scan(Range::prefix(b"pending/"))
        .unwrap()
        .next()
        .is_none());

    for (mut tx, key) in [
        (point, b"from-point".as_slice()),
        (range, b"from-range"),
        (removed, b"from-deletion"),
    ] {
        let result = tx
            .put(key, b"stale decision")
            .and_then(|()| tx.commit().map(|_| ()));
        assert!(matches!(result, Err(Error::Conflict)), "{result:?}");
        assert_eq!(store.get(key).unwrap(), None);
    }
    independent.put(b"unrelated-result", b"ok").unwrap();
    independent.commit().unwrap();
    assert_eq!(store.get(b"unrelated-result").unwrap().unwrap(), b"ok");
}

#[test]
fn simultaneous_transactions_on_the_same_counter_preserve_increments() {
    let directory = Directory::new();
    let store = directory.open();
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
fn corrupted_published_state_is_rejected_without_reinitialization() {
    for name in ["tablet/manifest", "tablet/sstables"] {
        let directory = Directory::new();
        let store = directory.open();
        write(&store, b"durable", b"value");
        store.maintain().unwrap();
        drop(store);
        let path = directory.0.join(name);
        assert!(fs::metadata(&path).unwrap().len() > 3);
        fs::write(&path, b"bad").unwrap();
        assert!(
            Store::open_existing(&directory.0).is_err(),
            "accepted damaged {name}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"bad");
        assert!(
            Store::open(&directory.0).is_err(),
            "reinitialized damaged {name}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"bad");
    }
}

#[test]
fn background_maintenance_publishes_committed_data_while_idle() {
    let directory = Directory::new();
    let store = directory.open();
    let manifest = directory.0.join("tablet/manifest");
    let initial = fs::read(&manifest).unwrap();
    let previous = store.snapshot().unwrap();
    let payload = vec![0xa5; 512 * 1024];
    write(&store, b"background", &payload);

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while fs::read(&manifest).unwrap() == initial {
        assert!(
            std::time::Instant::now() < deadline,
            "no published SSTable while idle"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(previous.get(b"background").unwrap(), None);
    assert_eq!(
        store.get(b"background").unwrap().as_deref(),
        Some(&payload[..])
    );
    drop((previous, store));
    assert_eq!(
        Store::open_existing(&directory.0)
            .unwrap()
            .get(b"background")
            .unwrap()
            .as_deref(),
        Some(&payload[..])
    );
}

#[test]
fn disjoint_point_and_prefix_reads_can_both_commit() {
    let directory = Directory::new();
    let store = directory.open();
    let mut first = store.begin().unwrap();
    assert!(first
        .scan(Range::prefix(b"orders/"))
        .unwrap()
        .next()
        .is_none());
    let mut second = store.begin().unwrap();
    assert_eq!(second.get(b"customers/one").unwrap(), None);
    first.put(b"orders/one", b"one").unwrap();
    second.put(b"customers/one", b"two").unwrap();
    second.commit().unwrap();
    first.commit().unwrap();
    assert_eq!(store.get(b"orders/one").unwrap().unwrap(), b"one");
    assert_eq!(store.get(b"customers/one").unwrap().unwrap(), b"two");
}

#[test]
fn failed_manifest_publication_fences_live_store_and_recovers_committed_wal() {
    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"base", b"old");
    store.maintain().unwrap();
    let manifest = fs::read(directory.0.join("tablet/manifest")).unwrap();

    // Opening the manifest staging file for writing must fail, even when
    // these tests run as root. The published manifest remains accessible.
    let obstacle = directory.0.join("tablet/metadata.tmp");
    fs::create_dir(&obstacle).unwrap();
    write(&store, b"new", b"acknowledged");
    assert!(store.maintain().is_err());
    assert!(store.check_health().is_err());
    assert!(store.begin().is_err());
    assert_eq!(
        fs::read(directory.0.join("tablet/manifest")).unwrap(),
        manifest
    );

    drop(store);
    fs::remove_dir(obstacle).unwrap();
    let reopened = Store::open_existing(&directory.0).unwrap();
    assert_eq!(reopened.get(b"base").unwrap().unwrap(), b"old");
    assert_eq!(reopened.get(b"new").unwrap().unwrap(), b"acknowledged");
    reopened.maintain().unwrap();
}

#[test]
fn compacted_blocks_are_reused_after_releasing_a_snapshot() {
    let directory = Directory::new();
    let store = directory.open();
    let path = directory.0.join("tablet/sstables");
    let overwrite = |value: u8| {
        write(&store, b"one key", &vec![value; 65_537]);
        store.maintain().unwrap();
    };
    overwrite(0);
    let first = store.snapshot().unwrap();
    for value in 1..=16 {
        overwrite(value);
    }
    assert_eq!(first.get(b"one key").unwrap().unwrap(), vec![0; 65_537]);
    drop(first);
    // Let every run pinned by the reader participate in a full compaction.
    // Repeating the same workload should then reuse the freed blocks.
    for value in 17..=48 {
        overwrite(value);
    }
    let steady_size = fs::metadata(&path).unwrap().len();
    for value in 49..=80 {
        overwrite(value);
    }
    assert_eq!(fs::metadata(path).unwrap().len(), steady_size);
    drop(store);
    assert_eq!(
        directory.open().get(b"one key").unwrap().unwrap(),
        vec![80; 65_537]
    );
}

#[test]
fn key_only_and_value_reads_share_one_merged_cursor_position() {
    let directory = Directory::new();
    let store = directory.open();
    let big = vec![0x77; 512 * 1024];
    let mut tx = store.begin().unwrap();
    for key in [b"a", b"b", b"c", b"e"] {
        tx.put(key, &big).unwrap();
    }
    tx.commit().unwrap();
    store.maintain().unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(b"b", b"new b").unwrap();
    assert!(tx.delete(b"c").unwrap());
    tx.put(b"d", b"new d").unwrap();
    tx.commit().unwrap();
    let snapshot = store.snapshot().unwrap();
    let mut scan = snapshot.scan(Range::all()).unwrap();
    assert_eq!(scan.next_key().unwrap().unwrap(), b"a");
    assert_eq!(
        scan.next().unwrap().unwrap(),
        (b"b".to_vec(), b"new b".to_vec())
    );
    assert_eq!(scan.next_key().unwrap().unwrap(), b"d");
    assert_eq!(scan.next().unwrap().unwrap(), (b"e".to_vec(), big));
    assert!(scan.next_key().is_none());
    assert!(scan.next().is_none());
}

#[test]
fn key_only_scan_does_not_open_overflow_values() {
    use std::io::{Seek, SeekFrom, Write};

    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"large", &vec![0xe7; 128 * 1024]);
    store.maintain().unwrap();

    drop(store);
    let store = directory.open();
    // Compaction may have left an older copy on free pages. Damage one byte
    // in every long payload run so the live value cannot be read either.
    let path = directory.0.join("tablet/sstables");
    let data = fs::read(&path).unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    let mut run = 0;
    for (offset, &byte) in data.iter().enumerate() {
        if byte == 0xe7 {
            run += 1;
            if run == 64 {
                file.seek(SeekFrom::Start(offset as u64)).unwrap();
                file.write_all(&[0]).unwrap();
            }
        } else {
            run = 0;
        }
    }
    file.sync_all().unwrap();
    drop(file);

    let snapshot = store.snapshot().unwrap();
    let mut keys = snapshot.scan(Range::all()).unwrap();
    assert_eq!(keys.next_key().unwrap().unwrap(), b"large");
    assert!(keys.next_key().is_none());
    assert!(snapshot.get(b"large").is_err());
}

#[test]
fn compaction_keeps_a_delete_that_masks_an_older_value() {
    let directory = Directory::new();
    let store = directory.open();
    for batch in 0..17u8 {
        let mut tx = store.begin().unwrap();
        tx.put(&[b'z', batch], b"filler").unwrap();
        if batch == 0 {
            tx.put(b"deleted", b"base value").unwrap();
        }
        if batch == 8 {
            assert!(tx.delete(b"deleted").unwrap());
        }
        tx.commit().unwrap();
        store.maintain().unwrap();
    }
    drop(store);
    let reopened = directory.open();
    assert_eq!(reopened.get(b"deleted").unwrap(), None);
    let snapshot = reopened.snapshot().unwrap();
    let expected: Vec<_> = (0..17)
        .map(|n| (vec![b'z', n], b"filler".to_vec()))
        .collect();
    assert_eq!(rows(&snapshot, Range::all()), expected);
}

#[test]
fn interrupted_bootstrap_is_retried_and_published_data_is_preserved() {
    let directory = Directory::new();
    // File metadata initialization can stop after creating the records file
    // or staging a manifest, before it installs the first manifest.
    let tablet_dir = directory.0.join("tablet");
    fs::create_dir_all(&tablet_dir).unwrap();
    fs::write(tablet_dir.join("metadata-records-0"), []).unwrap();
    fs::write(tablet_dir.join("metadata.tmp"), b"torn").unwrap();
    let store = directory.open();
    write(&store, b"durable", b"value");
    store.maintain().unwrap();
    drop(store);
    fs::remove_file(directory.0.join("tablet/manifest")).unwrap();
    fs::remove_dir_all(directory.0.join("wal")).unwrap();
    assert!(Store::open(&directory.0).is_err());
    assert!(!directory.0.join("wal").exists());
    assert!(!directory.0.join("tablet/manifest").exists());
}

#[test]
fn an_active_writer_can_be_flushed_and_resolved_after_maintenance() {
    for commit in [false, true] {
        let directory = Directory::new();
        let store = directory.open();
        let before = store.snapshot().unwrap();
        let value = vec![0x42; 128 * 1024];
        let mut held = store.begin().unwrap();
        held.put(b"still running", &value).unwrap();
        store.maintain().unwrap();
        assert!(store
            .runtime
            .tablets()
            .pin(DATASET)
            .unwrap()
            .coverage()
            .is_some());
        // The pinned root contains the row before a commit decision exists.
        let physical = store.runtime.tablets().pin(DATASET).unwrap();
        let (rows, _) = physical
            .estimate_scan(Bound::Unbounded, Bound::Unbounded, 1, &[])
            .unwrap();
        assert!(rows > 0);
        drop(physical);
        assert_eq!(
            held.get(b"still running").unwrap().as_deref(),
            Some(value.as_slice())
        );
        assert_eq!(store.get(b"still running").unwrap(), None);
        if commit {
            held.commit().unwrap();
        } else {
            held.rollback();
        }
        assert_eq!(before.get(b"still running").unwrap(), None);
        let expected = commit.then_some(value.as_slice());
        assert_eq!(store.get(b"still running").unwrap().as_deref(), expected);
        drop((before, store));
        assert_eq!(
            directory.open().get(b"still running").unwrap().as_deref(),
            expected
        );
    }
}

#[test]
fn reads_progress_during_maintenance_with_an_open_writer() {
    let directory = Directory::new();
    let store = directory.open();
    write(&store, b"key", b"value");
    let mut pending = store.begin().unwrap();
    pending.put(b"pending", &vec![3; 128 * 1024]).unwrap();
    let worker = store.clone();
    let (sent, done) = mpsc::channel();
    let thread = thread::spawn(move || sent.send(worker.maintain()).unwrap());
    assert_eq!(store.get(b"key").unwrap().as_deref(), Some(&b"value"[..]));
    assert_eq!(store.get(b"pending").unwrap(), None);
    done.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    thread.join().unwrap();
}

fn cross_segment_value() -> Vec<u8> {
    // Deliberately below the old global redo threshold and above the entire
    // small segment. Each quarter MiB has different bytes.
    (0..(2 * 1024 * 1024 + 113))
        .map(|offset| (offset >> 18) as u8)
        .collect()
}

#[test]
fn large_value_writer() {
    let Some(dir) = std::env::var_os("KV_TEST_LARGE_VALUE_DIR") else {
        return;
    };
    let store = Store::open(dir).unwrap();
    write(&store, b"anchor", b"acknowledged");
    let mut tx = store.begin().unwrap();
    tx.put(b"large", &cross_segment_value()).unwrap();
    if std::env::var("KV_TEST_LARGE_DECISION").unwrap() == "commit" {
        tx.commit().unwrap();
    }
    std::process::exit(91);
}

#[test]
fn large_value_crosses_private_wal_segments_and_partial_redo_stays_invisible() {
    for committed in [true, false] {
        let directory = Directory::new();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::large_value_writer", "--nocapture"])
            .env("KV_TEST_LARGE_VALUE_DIR", &directory.0)
            .env(
                "KV_TEST_LARGE_DECISION",
                if committed { "commit" } else { "incomplete" },
            )
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(91),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let wal_path = directory.0.join("wal");
        let mut segments = fs::read_dir(&wal_path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .collect::<Vec<_>>();
        segments.sort();
        assert!(
            segments.len() >= 3,
            "value must span several physical segments"
        );
        for segment in &segments {
            assert_eq!(fs::metadata(segment).unwrap().len(), 1024 * 1024);
        }

        let staged = wal_path.join("segment.log.tmp");
        if !committed {
            // Interrupt creation of the segment holding the final redo chunk.
            // Its unpublished file has a torn header. The older, fully written
            // chunks and the unrelated committed transaction stay on disk.
            fs::rename(segments.last().unwrap(), &staged).unwrap();
            let torn = fs::OpenOptions::new().write(true).open(&staged).unwrap();
            torn.set_len(17).unwrap();
            torn.sync_all().unwrap();
        }
        let store = Store::open_existing(&directory.0).unwrap();
        assert!(!staged.exists());
        assert_eq!(store.get(b"anchor").unwrap().unwrap(), b"acknowledged");
        let expected = committed.then(cross_segment_value);
        assert_eq!(store.get(b"large").unwrap().as_deref(), expected.as_deref());
        write(&store, b"after recovery", b"durable");
        store.maintain().unwrap();
        drop(store);
        assert!(
            !segments[0].exists(),
            "checkpoint did not release the old small segment"
        );
        let wal = wal::Stream::open(&wal_path).unwrap();
        assert_eq!(wal.segment_size(), wal::SegmentSize::Small);
        assert!(wal.progress().unwrap().base_lsn > 0);
        drop(wal);
        let reopened = Store::open_existing(&directory.0).unwrap();
        assert_eq!(
            reopened.get(b"large").unwrap().as_deref(),
            expected.as_deref()
        );
        assert_eq!(
            reopened.get(b"after recovery").unwrap().unwrap(),
            b"durable"
        );
    }
}
