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
use pgwire::messages::copy::{CopyData, CopyDone, CopyFail};
use sql::CopyRequest;
use std::fmt::Debug;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Seek, Write};
use std::path::{Component, Path, PathBuf};

pub(super) struct Input {
    request: CopyRequest,
    spool: BufWriter<File>,
    failure: Option<io::Error>,
}

// Walk the opt-in import directory by descriptor. A concurrent rename or
// symlink replacement must never redirect an open outside that directory.
fn import_file(path: &str) -> PgWireResult<File> {
    use rustix::fs::{openat, Mode, OFlags};
    let denied = || {
        errors::error(
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to COPY from file",
        )
    };
    let root = std::env::var_os("SEEKDB_COPY_ROOT")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or_else(denied)?;
    let relative = Path::new(path).strip_prefix(&root).map_err(|_| denied())?;
    let mut file = File::open(root).map_err(|_| denied())?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(denied());
        };
        file = File::from(openat(&file, name, flags, Mode::empty()).map_err(|_| denied())?);
    }
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    Ok(file)
}

impl QueryHandler {
    pub(super) fn start_copy(
        &self,
        session: &mut Session,
        request: CopyRequest,
    ) -> PgWireResult<Response> {
        let columns = request.column_count();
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
        if !request.is_input() {
            let mut spool = BufWriter::new(file);
            session
                .copy_to(request, &mut spool)
                .map_err(errors::query_error)?;
            spool.rewind()?;
            let mut reader = BufReader::new(spool.into_inner().map_err(|err| err.into_error())?);
            let lines = std::iter::from_fn(move || {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => None,
                    Ok(_) => Some(Ok(CopyData::new(line.into()))),
                    Err(error) => Some(Err(error.into())),
                }
            });
            return Ok(Response::CopyOut(CopyResponse::new(
                0,
                columns,
                stream::iter(lines),
            )));
        }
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
        });
        Ok(Response::CopyIn(CopyResponse::new(
            0,
            columns,
            stream::empty(),
        )))
    }

    fn finish_input(&self) -> PgWireResult<u64> {
        let Input {
            request,
            spool,
            failure,
        } = self.input.lock().unwrap().take().ok_or_else(unexpected)?;
        let mut session = self.session.lock().unwrap();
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
        let rows = self.finish_input();
        // Do not hold the session guard across socket writes. Send any
        // notices before both CommandComplete and a possible ErrorResponse.
        let notices = self.session.lock().unwrap().drain_notices().collect::<Vec<_>>();
        for notice in notices {
            client.feed(PgWireBackendMessage::NoticeResponse(output::notice_message(notice))).await?;
        }
        let tag = Tag::new("COPY").with_rows(rows? as usize);
        client
            .send(PgWireBackendMessage::CommandComplete(tag.into()))
            .await?;
        Ok(())
    }

    async fn on_copy_fail<C>(&self, _: &mut C, fail: CopyFail) -> PgWireError
    where
        C: ClientInfo + Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: Debug,
        PgWireError: From<C::Error>,
    {
        if let Some(input) = self.input.lock().unwrap().take() {
            if let Err(error) = self.session.lock().unwrap().cancel_copy(input.request) {
                return errors::query_error(error);
            }
        }
        errors::error(
            SqlState::QUERY_CANCELED,
            format!("COPY from stdin failed: {}", fail.message),
        )
    }
}
