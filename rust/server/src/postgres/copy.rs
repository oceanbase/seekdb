// Copyright (c) 2025 OceanBase.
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
use futures_util::{stream, Sink};
use pgwire::api::copy::CopyHandler;
use pgwire::api::results::CopyResponse;
use pgwire::messages::copy::{CopyData, CopyDone, CopyFail, CopyOutResponse};
use sql::CopyRequest;
use std::fmt::Debug;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

#[cfg(windows)]
mod windows;

pub(super) struct Input {
    request: CopyRequest,
    spool: BufWriter<File>,
    failure: Option<io::Error>,
    remainder: Option<Vec<String>>,
}

// Walk the opt-in import directory by descriptor. A concurrent rename or
// symlink replacement must never redirect an open outside that directory.
fn import_file(path: &str) -> PgWireResult<File> {
    let denied = || {
        errors::error(
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to COPY from file",
        )
    };
    let root = sql::copy_files::export_path(path).and_then(|file| file.parent().map(Path::to_path_buf))
        .or_else(|| std::env::var_os("SEEKDB_COPY_ROOT").map(PathBuf::from))
        .filter(|root| root.is_absolute())
        .ok_or_else(denied)?;
    let relative = Path::new(path).strip_prefix(&root).map_err(|_| denied())?;
    if !relative.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(denied());
    }
    let file = open_import(&root, relative).map_err(|_| denied())?;
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    Ok(file)
}

#[cfg(windows)]
use windows::open_import;

#[cfg(unix)]
fn open_import(root: &Path, relative: &Path) -> io::Result<File> {
    use rustix::fs::{openat, Mode, OFlags};
    let mut file = File::open(root)?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    for name in relative {
        file = File::from(openat(&file, name, flags, Mode::empty())?);
    }
    Ok(file)
}

// Prepare complete frames before committing a data-changing COPY. Replay
// the spool in bounded chunks, including records with quoted newlines.
struct Export(BufWriter<File>);

impl sql::CopyOutput for Export {
    fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut frame = bytes::BytesMut::new();
        pgwire::messages::Message::encode(&CopyData::new(bytes.to_vec().into()), &mut frame).map_err(io::Error::other)?;
        self.0.write_all(&frame)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

struct FileExport {
    destination: PathBuf,
    pending: Option<BufWriter<tempfile::NamedTempFile>>,
}

impl FileExport {
    fn open(path: &str) -> PgWireResult<Self> {
        let denied = || errors::error(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to COPY to file");
        let destination = sql::copy_files::export_path(path).ok_or_else(denied)?;
        let file = tempfile::NamedTempFile::new_in(destination.parent().ok_or_else(denied)?)?;
        Ok(Self { destination, pending: Some(BufWriter::new(file)) })
    }
}

impl sql::CopyOutput for FileExport {
    fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.pending.as_mut().ok_or(io::ErrorKind::BrokenPipe)?.write_all(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Publish by rename. Do not truncate an existing file or follow a
        // link at the destination, even if the name changes during COPY.
        if let Some(file) = self.pending.take() {
            file.into_inner().map_err(|e| e.into_error())?
                .persist(&self.destination).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

impl QueryHandler {
    pub(super) fn start_copy(
        &self,
        session: &mut Session,
        request: CopyRequest,
    ) -> PgWireResult<Response> {
        if let Some(path) = request.path().filter(|_| request.input_columns().is_none()) {
            let mut file = match FileExport::open(path) {
                Ok(file) => file,
                Err(error) => {
                    session.cancel_copy(request).map_err(errors::query_error)?;
                    return Err(error);
                }
            };
            let export = session.copy_to(request, &mut file).map_err(errors::query_error)?;
            let mut output = output::Rows::new(
                &self.output,
                &self.terminated,
                &self.output_closed,
                &Format::UnifiedText,
                None,
            );
            for notice in export.leading_notices {
                output.notice(notice).map_err(errors::query_error)?;
            }
            return Ok(Response::Execution(Tag::new("COPY").with_rows(export.rows)));
        }
        let file = match request.path().map_or_else(
            || tempfile::tempfile().map_err(PgWireError::from),
            import_file,
        ) {
            Ok(file) => file,
            Err(error) => {
                session.cancel_copy(request).map_err(errors::query_error)?;
                return Err(error);
            }
        };
        let format = i8::from(request.binary());
        let Some(columns) = request.input_columns() else {
            let mut spool = Export(BufWriter::new(file));
            let export = session.copy_to(request, &mut spool).map_err(errors::query_error)?;
            let mut file = spool.0.into_inner().map_err(|err| err.into_error())?;
            file.rewind()?;
            let mut output = output::Rows::new(
                &self.output,
                &self.terminated,
                &self.output_closed,
                &Format::UnifiedText,
                None,
            );
            for notice in export.leading_notices {
                output.notice(notice).map_err(errors::query_error)?;
            }
            let columns = i16::try_from(export.columns).map_err(|_| unexpected())?;
            output.send(&CopyOutResponse::new(format, columns, vec![i16::from(format); export.columns]))
                .map_err(errors::query_error)?;
            // Replay whole CopyData frames so termination between batches never
            // splits a >64 KiB CopyData frame before ErrorResponse.
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let mut batch = Vec::with_capacity(64 * 1024);
            let mut header = [0_u8; 5];
            loop {
                if self.terminated.load(Ordering::Acquire) {
                    if !batch.is_empty() {
                        output::write_frame(&self.output, &self.terminated, &self.output_closed, &batch)?;
                    }
                    return Err(errors::diagnostic(sql_error::Diagnostic::admin_shutdown()));
                }
                match reader.read_exact(&mut header) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(error.into()),
                }
                let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
                let payload_len = len.checked_sub(4).ok_or_else(unexpected)?;
                let frame_len = 5 + payload_len;
                if !batch.is_empty() && batch.len() + frame_len > 64 * 1024 {
                    output::write_frame(&self.output, &self.terminated, &self.output_closed, &batch)?;
                    batch.clear();
                    if self.terminated.load(Ordering::Acquire) {
                        return Err(errors::diagnostic(sql_error::Diagnostic::admin_shutdown()));
                    }
                }
                let start = batch.len();
                batch.resize(start + frame_len, 0);
                batch[start..start + 5].copy_from_slice(&header);
                reader.read_exact(&mut batch[start + 5..])?;
            }
            if !batch.is_empty() {
                output::write_frame(&self.output, &self.terminated, &self.output_closed, &batch)?;
            }
            output.send(&CopyDone::new()).map_err(errors::query_error)?;
            return Ok(Response::Execution(Tag::new("COPY").with_rows(export.rows)));
        };
        if request.path().is_some() {
            let rows = session
                .copy_from(request, &mut BufReader::new(file))
                .map_err(errors::query_error)?;
            return Ok(Response::Execution(
                Tag::new("COPY").with_rows(rows as usize),
            ));
        }
        *self.input.lock().unwrap() = Some(Input {
            request,
            spool: BufWriter::new(file),
            failure: None,
            remainder: None,
        });
        Ok(Response::CopyIn(CopyResponse::new(
            format,
            columns,
            stream::empty(),
        )))
    }

    pub(super) fn suspend_batch(&self, statements: &[&str]) -> PgWireResult<()> {
        let mut input = self.input.lock().unwrap();
        let pending = input.as_mut().ok_or_else(unexpected)?;
        pending.remainder = Some(statements.iter().map(|s| s.to_string()).collect());
        Ok(())
    }

    pub(super) fn take_remainder(&self) -> Option<Vec<String>> {
        self.input.lock().unwrap().as_mut()?.remainder.take()
    }

    pub(super) fn complete_input(&self) -> PgWireResult<Tag> {
        let rows = self.finish_input();
        let mut output = output::Rows::new(
            &self.output,
            &self.terminated,
            &self.output_closed,
            &Format::UnifiedText,
            None,
        );
        for notice in self.session.lock().drain_notices() {
            output.notice(notice).map_err(errors::query_error)?;
        }
        Ok(Tag::new("COPY").with_rows(rows? as usize))
    }

    fn finish_input(&self) -> PgWireResult<u64> {
        let Input {
            request,
            spool,
            failure, ..
        } = self.input.lock().unwrap().take().ok_or_else(unexpected)?;
        let mut session = self.session.lock();
        let file = match failure.map_or_else(|| spool.into_inner().map_err(|e| e.into_error()), Err)
        {
            Ok(file) => file,
            Err(error) => {
                session.cancel_copy(request).map_err(errors::query_error)?;
                return Err(error.into());
            }
        };
        session
            .copy_from(request, &mut BufReader::new(file))
            .map_err(errors::query_error)
    }
}

fn unexpected() -> PgWireError {
    errors::error(SqlState::PROTOCOL_VIOLATION, "unexpected COPY message")
}

#[async_trait]
impl CopyHandler for QueryHandler {
    async fn on_copy_data<C>(&self, _: &mut C, data: CopyData) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<C::Error>,
    {
        let mut state = self.input.lock().unwrap();
        let input = state.as_mut().ok_or_else(unexpected)?;
        // Drain the rest of the input on disk errors to preserve framing.
        if input.failure.is_none() {
            input.failure = input.spool.write_all(&data.data).err();
        }
        Ok(())
    }

    async fn on_copy_done<C>(&self, client: &mut C, _: CopyDone) -> PgWireResult<()>
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<C::Error>,
    {
        let tag = self.complete_input()?;
        client
            .send(PgWireBackendMessage::CommandComplete(tag.into()))
            .await?;
        Ok(())
    }

    async fn on_copy_fail<C>(&self, client: &mut C, fail: CopyFail) -> PgWireError
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<C::Error>,
    {
        if let Some(input) = self.input.lock().unwrap().take() {
            let mut session = self.session.lock();
            let cancel = if input.remainder.is_some() && client.transaction_status() == TransactionStatus::Idle {
                session.finish_simple_block(false)
            } else {
                session.cancel_copy(input.request)
            };
            if let Err(error) = cancel { return errors::query_error(error); }
        }
        errors::error(
            SqlState::QUERY_CANCELED,
            format!("COPY from stdin failed: {}", fail.message),
        )
    }
}
