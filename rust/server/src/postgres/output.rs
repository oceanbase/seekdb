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
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pgwire::api::portal::Format;
use pgwire::api::results::FieldInfo;
use pgwire::messages::data::RowDescription;
use pgwire::messages::Message;
use pgwire::types::format::FormatOptions;
use values::ScalarValue;
use sql::SelectColumn;

use super::types;

// An executor batch can be a single row. Bound buffering across batches of one statement.
const ROW_BUFFER_LIMIT: usize = 32 * 1024;

pub(super) fn notice_message(notice: sql::Notice) -> pgwire::messages::response::NoticeResponse {
    let sql::Notice { severity, state, message, detail, hint, context, position } = notice;
    let mut info = pgwire::error::ErrorInfo::new(severity.into(), state.code().into(), message);
    info.severity_nonlocalized = Some(severity.into());
    info.detail = detail;
    info.hint = hint;
    info.where_context = context;
    info.position = position.map(|p| p.to_string());
    info.into()
}

fn format_options(session: &sql::Session) -> Option<FormatOptions> {
    let style = session.date_style();
    let interval = session.interval_style();
    let extra = session.extra_float_digits();
    let bytea = session.bytea_output();
    (style != "ISO, MDY" || interval != "postgres" || extra != 1 || bytea != "hex").then(|| {
        let mut options = FormatOptions::default();
        options.bytea_output = bytea.to_owned();
        options.date_style = style.to_owned();
        options.extra_float_digits = extra;
        options.interval_style = interval.to_owned();
        options
    })
}

fn output_fields(
    columns: &[SelectColumn],
    format: &Format,
    options: Option<FormatOptions>,
) -> error::Result<Vec<FieldInfo>> {
    let fields = types::fields(columns, format)?;
    let Some(options) = options else { return Ok(fields) };
    let options = Arc::new(options);
    Ok(fields.into_iter().map(|field| field.with_format_options(options.clone())).collect())
}

pub(super) fn row_serializer(
    session: &sql::Session,
    columns: &[SelectColumn],
    binary: bool,
) -> error::Result<sql::RowSerializer> {
    let format = if binary { Format::UnifiedBinary } else { Format::UnifiedText };
    let fields = output_fields(columns, &format, format_options(session))?;
    let mut encoder = types::RowEncoder::new(columns, fields)?;
    let zone = session.statement_clock();
    Ok(Box::new(move |columns, values, names| {
        let row = encoder.encode(columns, values, names, &zone)?;
        // pgwire stores the field count separately. The buffer already
        // includes each field's length, including -1 for NULL.
        Ok((size_of::<i16>() + row.data.len()) as u64)
    }))
}

pub(super) struct Socket {
    pub(super) stream: Arc<TcpStream>,
    pub(super) terminated: tokio::sync::watch::Receiver<bool>,
}

pub(super) struct Rows<'a> {
    socket: &'a Socket,
    format: &'a Format,
    expected: Option<&'a [SelectColumn]>,
    encoder: Option<types::RowEncoder>,
    pending: BytesMut,
    count: usize,
    formats: Option<FormatOptions>,
    zone: sql::StatementClock,
}

impl<'a> Rows<'a> {
    pub(super) fn new(
        socket: &'a Socket,
        format: &'a Format,
        expected: Option<&'a [SelectColumn]>,
    ) -> Self {
        Self {
            socket,
            format,
            expected,
            encoder: None,
            pending: BytesMut::new(),
            count: 0,
            formats: None,
            zone: sql::StatementClock::UTC,
        }
    }

    pub(super) fn notice(&mut self, notice: sql::Notice) -> error::Result<()> {
        self.send(&notice_message(notice))
    }

    pub(super) fn set_format(&mut self, session: &sql::Session) {
        self.formats = format_options(session);
        self.zone = session.statement_clock();
    }

    pub(super) fn report(&mut self, session: &mut sql::Session) -> error::Result<()> {
        for (name, value) in session.parameter_changes() {
            if value.is_ascii() {
                self.send(&pgwire::messages::startup::ParameterStatus::new(name.to_owned(), value))?;
                continue;
            }
            let bytes = match session.encode_parameter(name, &value) {
                Ok(bytes) => bytes,
                Err(warning) => {
                    self.notice(*warning)?;
                    continue;
                }
            };
            // ParameterStatus takes two C strings in the client encoding.
            // pgwire's String fields only support UTF-8.
            use bytes::BufMut;
            let len = i32::try_from(6 + name.len() + bytes.len()).map_err(|_| sql_error::invalid_row())?;
            self.pending.put_u8(b'S');
            self.pending.put_i32(len);
            self.pending.extend_from_slice(name.as_bytes());
            self.pending.put_u8(0);
            self.pending.extend_from_slice(&bytes);
            self.pending.put_u8(0);
            self.flush()?;
        }
        Ok(())
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn write(
        &mut self,
        columns: &[SelectColumn],
        batch: Vec<Vec<ScalarValue>>,
        names: sql::ObjectNames<'_>,
    ) -> error::Result<()> {
        if self.encoder.is_none() {
            // Extended Bind always selects the result formats explicitly.
            let format = if self.expected.is_none() && names.binary_cursor() {
                &Format::UnifiedBinary
            } else {
                self.format
            };
            let fields = output_fields(columns, format, self.formats.take())?;
            if let Some(expected) = self.expected {
                if expected.len() != columns.len()
                    || expected
                        .iter()
                        .zip(columns)
                        .any(|(old, new)| old.descriptor.sql_type != new.descriptor.sql_type)
                {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        "cached statement cannot change result type",
                    )
                    .into());
                }
            } else {
                self.send(&RowDescription::new(
                    fields.iter().map(Into::into).collect(),
                ))?;
            }
            self.encoder = Some(types::RowEncoder::new(columns, fields)?);
        }
        for row in batch {
            let row = self.encoder.as_mut().unwrap().encode(columns, &row, names, &self.zone)?;
            self.append(&row)?;
            self.count += 1;
            // Let the client consume the first row even if producing the next
            // row blocks. Batch only the remainder of the result.
            if self.count == 1 || self.pending.len() >= ROW_BUFFER_LIMIT {
                self.flush()?;
            }
        }
        Ok(())
    }

    pub(super) fn send(&mut self, message: &impl Message) -> error::Result<()> {
        self.append(message)?;
        self.flush()
    }

    fn append(&mut self, message: &impl Message) -> error::Result<()> {
        let start = self.pending.len();
        // pgwire can append the message tag before rejecting an oversized frame.
        message.encode(&mut self.pending).map_err(|_| {
            self.pending.truncate(start);
            sql_error::invalid_row().into()
        })
    }

    // The handler flushes pgwire before entering SQL execution. It is the only
    // writer on this worker until the synchronous executor returns.
    pub(super) fn flush(&mut self) -> error::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let result = write_frame(self.socket, &self.pending);
        self.pending.clear();
        result.map_err(|error| sql::OutputError(error).into())
    }
}

pub(super) fn write_copy_chunk(socket: &Socket, bytes: &[u8]) -> io::Result<()> {
    // A fast reader may never block. The previous chunk can end mid-CopyData,
    // so cancellation here must close the stream before sending any error.
    if *socket.terminated.borrow() {
        let _ = socket.stream.shutdown(Shutdown::Both);
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    write_frame(socket, bytes)
}

fn write_frame(socket: &Socket, frame: &[u8]) -> io::Result<()> {
    write_bytes(socket, frame).inspect_err(|_| {
        // Neither row output nor COPY can follow a partial frame with ErrorResponse.
        let _ = socket.stream.shutdown(Shutdown::Both);
    })
}

fn write_bytes(output: &Socket, mut frame: &[u8]) -> io::Result<()> {
    let mut socket = output.stream.as_ref();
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
                // A client that stopped reading cannot drain a partial frame
                // or receive a fatal response. Do not retain its locks for 30s.
                if *output.terminated.borrow() {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let millis = remaining.as_millis().clamp(1, 100) as i32;
                crate::socket_wait::writable(socket, millis)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
