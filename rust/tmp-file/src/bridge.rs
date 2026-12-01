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

use crate::{Buffer, Engine, Error, FileId, Options, Request};

#[cxx::bridge(namespace = "oceanbase::tmp_file::rust_io")]
mod ffi {
    #[derive(Clone, Copy)]
    enum Code {
        Ok,
        Invalid,
        Closed,
        Sealed,
        Busy,
        End,
        Timeout,
        Canceled,
        DiskQuota,
        DiskFull,
        BufferQuota,
        Io,
    }

    #[derive(Clone, Copy)]
    struct Status {
        code: Code,
        os_error: i32,
    }

    struct Snapshot {
        len: u64,
        prefix: u64,
        sealed: bool,
        group: i64,
        writes: u64,
        reads: u64,
        read_bytes: u64,
    }

    struct Usage {
        disk_bytes: u64,
        buffer_bytes: u64,
        write_buffer_bytes: u64,
        cache_bytes: u64,
        disk_limit: u64,
    }

    extern "Rust" {
        type Service;
        type IoRequest;

        fn new_service(
            data_dir: &str,
            disk_limit: u64,
            buffer_limit: u64,
            status: &mut Status,
        ) -> Box<Service>;
        fn new_group(self: &Service, id: &mut i64) -> Status;
        fn open(self: &Service, group: i64, id: &mut i64) -> Status;
        fn close(self: &Service, id: i64) -> Status;
        fn seal(self: &Service, id: i64, timeout_ms: u64) -> Status;
        fn reclaim(self: &Service, id: i64, offset: i64) -> Status;
        fn snapshot(self: &Service, id: i64, snapshot: &mut Snapshot) -> Status;
        fn files(self: &Service) -> Vec<i64>;
        fn usage(self: &Service) -> Usage;
        fn shutdown(self: &Service) -> Status;
        fn configure(self: &Service, disk_limit: u64, buffer_limit: u64);
        fn append(
            self: &Service,
            id: i64,
            data: &[u8],
            timeout_ms: u64,
            status: &mut Status,
        ) -> Box<IoRequest>;
        fn read(
            self: &Service,
            id: i64,
            offset: i64,
            size: usize,
            timeout_ms: u64,
            status: &mut Status,
        ) -> Box<IoRequest>;

        fn read_at(
            self: &Service,
            id: i64,
            offset: u64,
            dst: &mut [u8],
            timeout_ms: u64,
            status: &mut Status,
        ) -> Box<IoRequest>;

        fn wait(self: &mut IoRequest) -> Status;
        fn is_finished(self: &IoRequest) -> bool;
        fn done(self: &IoRequest) -> usize;
        fn copy_read(self: &mut IoRequest, dst: &mut [u8]) -> Status;
    }
}

use ffi::{Code, Snapshot, Status, Usage};

impl From<crate::Result<()>> for Status {
    fn from(result: crate::Result<()>) -> Self {
        let mut os_error = 0;
        let code = match result {
            Ok(()) => Code::Ok,
            Err(Error::Invalid) => Code::Invalid,
            Err(Error::Closed) => Code::Closed,
            Err(Error::Sealed) => Code::Sealed,
            Err(Error::Busy) => Code::Busy,
            Err(Error::End) => Code::End,
            Err(Error::Timeout) => Code::Timeout,
            Err(Error::Canceled) => Code::Canceled,
            Err(Error::DiskQuota) => Code::DiskQuota,
            Err(Error::DiskFull) => Code::DiskFull,
            Err(Error::BufferQuota) => Code::BufferQuota,
            Err(Error::Io(error)) => {
                os_error = error.raw_os_error().unwrap_or_default();
                match error.kind() {
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
                        Code::DiskFull
                    }
                    _ => Code::Io,
                }
            }
        };
        Status { code, os_error }
    }
}

pub struct Service(Option<Engine>);

fn new_service(
    data_dir: &str,
    disk_limit: u64,
    buffer_limit: u64,
    status: &mut Status,
) -> Box<Service> {
    let root = std::path::Path::new(data_dir).join("spill");
    let options = Options {
        segment_size: 8 * 1024 * 1024,
        disk_limit: effective_disk_limit(disk_limit),
        buffer_limit,
        max_requests: 512,
        workers: 4,
        // Leave bounded headroom on the shared data volume for persistent writes.
        min_free_space: file_io::space(&root)
            .or_else(|_| file_io::space(std::path::Path::new(data_dir)))
            .map_or(0, |space| (space.capacity / 20).min(1024 * 1024 * 1024)),
    };
    match Engine::new(&root, options) {
        Ok(engine) => {
            *status = Ok(()).into();
            Box::new(Service(Some(engine)))
        }
        Err(error) => {
            *status = Err(error).into();
            Box::new(Service(None))
        }
    }
}

fn effective_disk_limit(limit: u64) -> u64 {
    if limit == 0 {
        i64::MAX as u64
    } else {
        limit
    }
}

impl Service {
    fn engine(&self) -> &Engine {
        // C++ retains the service only after successful initialization.
        self.0.as_ref().unwrap()
    }

    fn new_group(&self, id: &mut i64) -> Status {
        self.engine().new_group().map(|group| *id = group).into()
    }

    fn open(&self, group: i64, id: &mut i64) -> Status {
        self.engine()
            .open(group)
            .map(|opened| *id = opened.as_raw() as i64)
            .into()
    }

    fn close(&self, id: i64) -> Status {
        self.engine().close(FileId::from_raw(id as u64)).into()
    }

    fn seal(&self, id: i64, timeout_ms: u64) -> Status {
        self.engine()
            .seal(FileId::from_raw(id as u64), deadline(timeout_ms))
            .into()
    }

    fn reclaim(&self, id: i64, offset: i64) -> Status {
        self.engine()
            .reclaim_prefix(FileId::from_raw(id as u64), offset as u64)
            .into()
    }

    fn snapshot(&self, id: i64, out: &mut Snapshot) -> Status {
        self.engine()
            .snapshot(FileId::from_raw(id as u64))
            .map(|snapshot| {
                *out = Snapshot {
                    len: snapshot.len,
                    prefix: snapshot.prefix,
                    sealed: snapshot.sealed,
                    group: snapshot.group,
                    writes: snapshot.writes,
                    reads: snapshot.reads,
                    read_bytes: snapshot.read_bytes,
                };
            })
            .into()
    }

    fn files(&self) -> Vec<i64> {
        self.engine()
            .files()
            .into_iter()
            .map(|id| id.as_raw() as i64)
            .collect()
    }

    fn usage(&self) -> Usage {
        let usage = self.engine().usage();
        Usage {
            disk_bytes: usage.disk_bytes,
            buffer_bytes: usage.buffer_bytes,
            write_buffer_bytes: usage.write_buffer_bytes,
            cache_bytes: usage.cache_bytes,
            disk_limit: usage.disk_limit,
        }
    }

    fn shutdown(&self) -> Status {
        self.engine().shutdown().into()
    }

    fn configure(&self, disk_limit: u64, buffer_limit: u64) {
        self.engine()
            .configure(effective_disk_limit(disk_limit), buffer_limit);
    }

    fn append(&self, id: i64, data: &[u8], timeout_ms: u64, status: &mut Status) -> Box<IoRequest> {
        IoRequest::submitted(
            self.engine()
                .append(FileId::from_raw(id as u64), data, deadline(timeout_ms))
                .map(Pending::AcceptedWrite),
            status,
        )
    }

    fn read_at(
        &self,
        id: i64,
        offset: u64,
        dst: &mut [u8],
        timeout_ms: u64,
        status: &mut Status,
    ) -> Box<IoRequest> {
        let result = self.engine().read_at(
            FileId::from_raw(id as u64),
            offset,
            dst,
            deadline(timeout_ms),
        );
        let mut done = 0;
        *status = result.map(|len| done = len).into();
        Box::new(IoRequest {
            pending: None,
            buffer: None,
            done,
            status: *status,
        })
    }

    fn read(
        &self,
        id: i64,
        offset: i64,
        size: usize,
        timeout_ms: u64,
        status: &mut Status,
    ) -> Box<IoRequest> {
        let offset = u64::try_from(offset).ok();
        IoRequest::submitted(
            self.engine()
                .read(
                    FileId::from_raw(id as u64),
                    offset,
                    size,
                    deadline(timeout_ms),
                )
                .map(Pending::Read),
            status,
        )
    }
}

fn deadline(timeout_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(timeout_ms.min(i64::MAX as u64 / 1000))
}

enum Pending {
    Read(Request<Buffer>),
    // C++ exposes the accepted byte count when the caller waits on the handle.
    AcceptedWrite(usize),
}

pub struct IoRequest {
    pending: Option<Pending>,
    buffer: Option<Buffer>,
    done: usize,
    status: Status,
}

impl IoRequest {
    fn submitted(result: crate::Result<Pending>, status: &mut Status) -> Box<Self> {
        let pending = match result {
            Ok(request) => {
                *status = Ok(()).into();
                Some(request)
            }
            Err(error) => {
                *status = Err(error).into();
                None
            }
        };
        Box::new(Self {
            pending,
            buffer: None,
            done: 0,
            status: *status,
        })
    }

    fn wait(&mut self) -> Status {
        if let Some(pending) = self.pending.take() {
            self.status = match pending {
                Pending::Read(read) => read.wait().map(|buffer| {
                    self.done = buffer.as_ref().len();
                    self.buffer = Some(buffer);
                }),
                Pending::AcceptedWrite(done) => {
                    self.done = done;
                    Ok(())
                }
            }
            .into();
        }
        self.status
    }

    fn is_finished(&self) -> bool {
        self.pending.is_none()
    }

    fn done(&self) -> usize {
        self.done
    }

    fn copy_read(&mut self, dst: &mut [u8]) -> Status {
        if let Some(buffer) = self.buffer.take() {
            let bytes = buffer.as_ref();
            let Some(dst) = dst.get_mut(..bytes.len()) else {
                return Err(Error::Invalid).into();
            };
            dst.copy_from_slice(bytes);
        }
        Ok(()).into()
    }
}
