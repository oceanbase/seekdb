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
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pgwire::api::portal::Format;
use pgwire::api::results::DataRowEncoder;
use pgwire::error::ErrorInfo;
use pgwire::messages::data::RowDescription;
use pgwire::messages::response::NoticeResponse;
use pgwire::messages::Message;
use row_data::Value;
use sql_engine::SelectColumn;

use crate::session::QueryError;

use super::types;

pub(super) struct Rows<'a> {
    socket: &'a TcpStream,
    format: &'a Format,
    expected: Option<&'a [SelectColumn]>,
    encoder: Option<DataRowEncoder>,
    frame: BytesMut,
    count: usize,
}

impl<'a> Rows<'a> {
    pub(super) fn new(
        socket: &'a TcpStream,
        format: &'a Format,
        expected: Option<&'a [SelectColumn]>,
    ) -> Self {
        Self {
            socket,
            format,
            expected,
            encoder: None,
            frame: BytesMut::new(),
            count: 0,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn notice(&mut self, message: &str) -> Result<(), QueryError> {
        self.send(&NoticeResponse::from(ErrorInfo::new(
            "NOTICE".into(),
            "42P07".into(),
            message.into(),
        )))
    }

    pub(super) fn write(
        &mut self,
        columns: &[SelectColumn],
        batch: Vec<Vec<Value>>,
    ) -> Result<(), QueryError> {
        if self.encoder.is_none() {
            let fields = types::fields(columns, self.format)?;
            if let Some(expected) = self.expected {
                if expected.len() != columns.len()
                    || expected
                        .iter()
                        .zip(columns)
                        .any(|(old, new)| old.descriptor.ty != new.descriptor.ty)
                {
                    return Err(QueryError::ChangedResultType);
                }
            } else {
                self.send(&RowDescription::new(
                    fields.iter().map(Into::into).collect(),
                ))?;
            }
            self.encoder = Some(DataRowEncoder::new(Arc::new(fields)));
        }
        for row in batch {
            let frame = types::encode(self.encoder.as_mut().unwrap(), columns, row)?;
            self.send(&frame)?;
            self.count += 1;
        }
        Ok(())
    }

    // The handler flushes pgwire before entering SQL execution. It is the only
    // writer on this worker until the synchronous executor returns.
    fn send(&mut self, message: &impl Message) -> Result<(), QueryError> {
        self.frame.clear();
        message
            .encode(&mut self.frame)
            .map_err(|_| QueryError::InvalidRow)?;
        if let Err(error) = write_frame(self.socket, &self.frame) {
            // A partial frame cannot be followed by a protocol error response.
            let _ = self.socket.shutdown(Shutdown::Both);
            return Err(error.into());
        }
        Ok(())
    }
}

fn write_frame(mut socket: &TcpStream, mut frame: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !frame.is_empty() {
        if crate::shutdown::requested() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match socket.write(frame) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => frame = &frame[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let mut fd = libc::pollfd {
                    fd: socket.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let millis = remaining.as_millis().clamp(1, 100) as libc::c_int;
                // SAFETY: the socket and descriptor remain live throughout poll.
                if unsafe { libc::poll(&mut fd, 1, millis) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
