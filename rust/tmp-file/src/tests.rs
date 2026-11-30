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
use std::time::Duration;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "tmp-file-tests-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn options() -> Options {
    Options {
        segment_size: 4096,
        disk_limit: 32 * 1024,
        buffer_limit: 16 * 1024,
        max_requests: 10,
        workers: 2,
        min_free_space: 0,
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[test]
fn seal_and_reclaim_preserve_logical_offsets() {
    let root = TestDir::new();
    let engine = Engine::new(&root.0, options()).unwrap();
    let id = engine.open(0).unwrap();
    let bytes: Vec<_> = (0..12500).map(|i| (i % 251) as u8).collect();
    for chunk in bytes.chunks(1800) {
        assert_eq!(
            engine
                .append(id, chunk, deadline())
                .unwrap()
                .wait()
                .unwrap(),
            chunk.len()
        );
    }
    engine.seal(id).unwrap();
    assert!(matches!(
        engine.append(id, b"x", deadline()),
        Err(Error::Sealed)
    ));
    assert_eq!(
        fs::read_dir(engine.directory.path.clone()).unwrap().count(),
        4
    );
    engine.reclaim_prefix(id, 8200).unwrap();
    assert_eq!(engine.usage().disk_bytes, 12500 - 8192);
    assert_eq!(
        fs::read_dir(engine.directory.path.clone()).unwrap().count(),
        2
    );
    assert_eq!(
        engine.snapshot(id).unwrap(),
        FileSnapshot {
            len: 12500,
            prefix: 8200,
            sealed: true,
            group: 0,
            writes: 7,
            reads: 0,
            read_bytes: 0,
        }
    );
    assert_eq!(
        engine
            .read(id, Some(8199), 4, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &[0, bytes[8200], bytes[8201], bytes[8202]]
    );
    assert_eq!(
        engine
            .read(id, Some(12287), 9, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &bytes[12287..12296]
    );
    assert_eq!(
        engine
            .read(id, None, 9000, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &bytes[8200..]
    );
    assert!(matches!(
        engine.read(id, None, 1, deadline()),
        Err(Error::End)
    ));
    engine.reclaim_prefix(id, 12500).unwrap();
    assert_eq!(engine.usage().disk_bytes, 0);
    assert_eq!(
        fs::read_dir(engine.directory.path.clone()).unwrap().count(),
        0
    );
}

#[test]
fn quota_failure_can_be_retried_after_another_file_closes() {
    let root = TestDir::new();
    let engine = Engine::new(
        &root.0,
        Options {
            disk_limit: 9000,
            ..options()
        },
    )
    .unwrap();
    let first = engine.open(0).unwrap();
    let second = engine.open(0).unwrap();
    engine
        .append(first, &[1; 1024], deadline())
        .unwrap()
        .wait()
        .unwrap();
    engine
        .append(second, &[2; 1000], deadline())
        .unwrap()
        .wait()
        .unwrap();
    assert!(matches!(
        engine
            .append(second, &[3; 7100], deadline())
            .unwrap()
            .wait(),
        Err(Error::DiskQuota)
    ));
    assert_eq!(engine.snapshot(second).unwrap().len, 1000);
    assert_eq!(
        engine
            .read(second, None, 4096, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &[2; 1000]
    );
    engine.close(first).unwrap();
    engine
        .append(second, &[3; 7100], deadline())
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(engine.usage().disk_bytes, 8100);
    assert_eq!(
        engine
            .read(second, Some(1000), 7100, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &[3; 7100]
    );
}

#[test]
fn close_and_prefix_reclaim_keep_admitted_reads_alive() {
    let root = TestDir::new();
    let engine = Engine::new(
        &root.0,
        Options {
            workers: 1,
            ..options()
        },
    )
    .unwrap();
    let id = engine.open(0).unwrap();
    engine
        .append(id, &[2; 8192], deadline())
        .unwrap()
        .wait()
        .unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let gate = engine
        .runtime
        .read()
        .unwrap()
        .as_ref()
        .unwrap()
        .spawn_blocking(move || receive.recv().unwrap());
    let read_a = engine.read(id, None, 4096, deadline()).unwrap();
    let read_b = engine.read(id, None, 4096, deadline()).unwrap();
    engine.reclaim_prefix(id, 8192).unwrap();
    engine.close(id).unwrap();
    assert_eq!(engine.usage().disk_bytes, 8192);
    assert!(matches!(
        engine.read(id, None, 1, deadline()),
        Err(Error::Closed)
    ));
    send.send(()).unwrap();
    drop(gate);
    assert_eq!(read_a.wait().unwrap().as_ref(), &[2; 4096]);
    assert_eq!(read_b.wait().unwrap().as_ref(), &[2; 4096]);
    assert_eq!(engine.usage().disk_bytes, 0);
    assert_eq!(engine.usage().buffer_bytes, 0);
}

#[test]
fn timeout_and_cancel_do_not_commit_queued_appends() {
    let root = TestDir::new();
    let engine = Engine::new(
        &root.0,
        Options {
            workers: 1,
            ..options()
        },
    )
    .unwrap();
    let first = engine.open(0).unwrap();
    let second = engine.open(0).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let gate = engine
        .runtime
        .read()
        .unwrap()
        .as_ref()
        .unwrap()
        .spawn_blocking(move || receive.recv().unwrap());
    let timed = engine
        .append(
            first,
            &[1; 2000],
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap();
    let canceled = engine.append(second, &[2; 2000], deadline()).unwrap();
    canceled.cancel();
    assert!(matches!(canceled.wait(), Err(Error::Canceled)));
    assert!(matches!(timed.wait(), Err(Error::Timeout)));
    assert_eq!(engine.usage().buffer_bytes, 4000);
    send.send(()).unwrap();
    drop(gate);
    drop(engine);
    assert!(!root.0.join("segments").exists());
}

#[test]
fn startup_owns_and_cleans_only_the_reserved_directory() {
    let root = TestDir::new();
    fs::create_dir(root.0.join("segments")).unwrap();
    fs::write(root.0.join("segments/stale"), b"stale").unwrap();
    fs::write(root.0.join("keep"), b"persistent").unwrap();
    let engine = Engine::new(&root.0, options()).unwrap();
    assert!(matches!(Engine::new(&root.0, options()), Err(Error::Busy)));
    assert_eq!(fs::read_dir(root.0.join("segments")).unwrap().count(), 0);
    drop(engine);
    assert!(!root.0.join("segments").exists());
    assert_eq!(fs::read(root.0.join("keep")).unwrap(), b"persistent");
}

#[cfg(target_os = "linux")]
#[test]
fn enospc_does_not_commit_or_leak_reserved_disk_bytes() {
    use std::os::unix::fs::symlink;

    let root = TestDir::new();
    let engine = Engine::new(&root.0, options()).unwrap();
    let file = engine.open(0).unwrap();
    let path = engine.directory.path.join(format!("{}-0", file.as_raw()));
    symlink("/dev/full", &path).unwrap();
    assert!(matches!(
        engine.append(file, b"spill", deadline()).unwrap().wait(),
        Err(Error::Io(error)) if error.kind() == io::ErrorKind::StorageFull
    ));
    assert_eq!(engine.snapshot(file).unwrap().len, 0);
    assert_eq!(engine.usage().disk_bytes, 0);
    assert!(!path.exists());
    engine
        .append(file, b"retry", deadline())
        .unwrap()
        .wait()
        .unwrap();
}

#[test]
fn growing_and_consuming_a_file_reuses_a_fixed_quota() {
    let root = TestDir::new();
    let engine = Engine::new(
        &root.0,
        Options {
            disk_limit: 8192,
            ..options()
        },
    )
    .unwrap();
    let file = engine.open(0).unwrap();
    for index in 0..256 {
        let data = [index as u8; 4096];
        engine
            .append(file, &data, deadline())
            .unwrap()
            .wait()
            .unwrap();
        let offset = index * 4096;
        assert_eq!(
            engine
                .read(file, Some(offset), data.len(), deadline())
                .unwrap()
                .wait()
                .unwrap()
                .as_ref(),
            &data
        );
        engine
            .reclaim_prefix(file, offset + data.len() as u64)
            .unwrap();
        assert_eq!(engine.usage().disk_bytes, 0);
        assert_eq!(fs::read_dir(&engine.directory.path).unwrap().count(), 0);
    }
    assert_eq!(engine.snapshot(file).unwrap().len, 1024 * 1024);
}

#[test]
fn runtime_quota_changes_apply_to_subsequent_reservations() {
    let root = TestDir::new();
    let engine = Engine::new(&root.0, options()).unwrap();
    let file = engine.open(0).unwrap();
    engine
        .append(file, b"row", deadline())
        .unwrap()
        .wait()
        .unwrap();
    engine.configure(3, 8192);
    assert!(matches!(
        engine.append(file, b"x", deadline()).unwrap().wait(),
        Err(Error::DiskQuota)
    ));
    engine.configure(8192, 3);
    assert!(matches!(
        engine.append(file, b"1234", deadline()),
        Err(Error::BufferQuota)
    ));
    engine
        .append(file, b"abc", deadline())
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(engine.snapshot(file).unwrap().len, 6);
}

#[test]
fn synchronous_reads_borrow_the_destination_and_preserve_the_cursor() {
    let root = TestDir::new();
    let engine = Engine::new(&root.0, options()).unwrap();
    let id = engine.open(0).unwrap();
    engine
        .append(id, &[5; 8192], deadline())
        .unwrap()
        .wait()
        .unwrap();
    engine.reclaim_prefix(id, 4096).unwrap();
    let mut dst = [99; 12];
    assert_eq!(engine.read_at(id, 4090, &mut dst, deadline()).unwrap(), 12);
    assert_eq!(dst, [0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 5, 5]);
    assert_eq!(engine.read_at(id, 8190, &mut dst, deadline()).unwrap(), 2);
    assert_eq!(&dst[..3], &[5, 5, 0]);
    assert_eq!(
        engine
            .read(id, None, 1, deadline())
            .unwrap()
            .wait()
            .unwrap()
            .as_ref(),
        &[5]
    );
    assert_eq!(engine.usage().buffer_bytes, 0);
}

#[test]
fn cached_positioned_reads_respect_prefix_reclamation_and_close() {
    let root = TestDir::new();
    let len = MIN_CACHED_READ;
    let engine = Engine::new(
        &root.0,
        Options {
            segment_size: len as u64,
            disk_limit: 2 * len as u64,
            buffer_limit: 8 * len as u64,
            ..options()
        },
    )
    .unwrap();
    let file = engine.open(0).unwrap();
    let src = vec![7; 2 * len];
    engine
        .append(file, &src, deadline())
        .unwrap()
        .wait()
        .unwrap();
    let mut dst = vec![0; len];
    engine.read_at(file, 0, &mut dst, deadline()).unwrap();
    assert_eq!(engine.usage().cache_bytes, len as u64);
    assert_eq!(engine.usage().buffer_bytes, 0);
    engine.read_at(file, 0, &mut dst, deadline()).unwrap();
    assert_eq!(&dst, &src[..len]);
    engine.reclaim_prefix(file, len as u64).unwrap();
    assert_eq!(engine.usage().cache_bytes, 0);
    engine.read_at(file, 0, &mut dst, deadline()).unwrap();
    assert!(dst.iter().all(|&byte| byte == 0));
    engine
        .read_at(file, len as u64, &mut dst, deadline())
        .unwrap();
    assert_eq!(engine.usage().cache_bytes, len as u64);
    engine.close(file).unwrap();
    assert_eq!(engine.usage().cache_bytes, 0);
    assert_eq!(engine.usage().disk_bytes, 0);
}

#[test]
fn limits_open_segments_and_reuses_reclaimed_slots() {
    let root = TestDir::new();
    let engine = Engine::new(
        &root.0,
        Options {
            segment_size: 1,
            ..options()
        },
    )
    .unwrap();
    let file = engine.open(0).unwrap();
    let bytes = vec![3; MAX_RETAINED_SEGMENT_FILES as usize + 1];
    engine
        .append(file, &bytes, deadline())
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(
        engine.directory.retained_files.used(),
        MAX_RETAINED_SEGMENT_FILES
    );

    let mut last = [0];
    let offset = MAX_RETAINED_SEGMENT_FILES;
    engine.read_at(file, offset, &mut last, deadline()).unwrap();
    assert_eq!(last, [3]);
    assert_eq!(
        engine.directory.retained_files.used(),
        MAX_RETAINED_SEGMENT_FILES
    );

    engine.reclaim_prefix(file, offset).unwrap();
    assert_eq!(engine.directory.retained_files.used(), 0);
    engine.read_at(file, offset, &mut last, deadline()).unwrap();
    assert_eq!(last, [3]);
    assert_eq!(engine.directory.retained_files.used(), 1);
    engine.close(file).unwrap();
    assert_eq!(engine.directory.retained_files.used(), 0);
}
