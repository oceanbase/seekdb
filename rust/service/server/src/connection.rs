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

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::time::Duration;

use crate::session::{QueryError, Reply, SERVER_STATUS_AUTOCOMMIT, Session};
use engine_runtime::Instance;
use mysql_wire::{capability as caps, handshake, login, native_password, packet, prepared};
use row_data::Value;

const CAPABILITIES: u32 = caps::CLIENT_PROTOCOL_41
    | caps::CLIENT_TRANSACTIONS
    | caps::CLIENT_CONNECT_WITH_DB
    | caps::CLIENT_SECURE_CONNECTION
    | caps::CLIENT_PLUGIN_AUTH
    | caps::CLIENT_CONNECT_ATTRS
    | caps::CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA;
mod statements;

const MAX_REQUEST: usize = 32 * 1024 * 1024;
const MAX_LOGIN: usize = 1024 * 1024;

pub(crate) fn serve(
    stream: &mut TcpStream,
    instance: &Instance,
    config: &variables::instance::Config,
    id: u32,
    verifier: &[u8],
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let settings = config.snapshot();
    let greeting_status =
        u16::from(settings.effective.boolean(variables::Key::AUTOCOMMIT)) * SERVER_STATUS_AUTOCOMMIT;
    let scramble =
        native_password::fresh_challenge().ok_or_else(|| io::Error::other("generate challenge"))?;
    stream.write_all(&handshake::build_greeting(
        id,
        &scramble,
        settings.effective.text(variables::Key::VERSION).as_bytes(),
        CAPABILITIES,
        greeting_status,
    ))?;
    let mut request = Vec::new();
    let sequence = read_message(stream, 1, MAX_LOGIN, &mut request)?;
    let authenticated = login::parse_login(&request, CAPABILITIES).filter(|login| {
        field(&request, login.user) == Some(b"root")
            && field(&request, login.auth).is_some_and(|response| {
                native_password::password_matches(response, &scramble, verifier).unwrap_or(false)
            })
    });
    let Some(authenticated) = authenticated else {
        return send_error(stream, sequence, 1045, b"28000", b"Access denied");
    };
    let mut session = Session::new(instance, config, stream.try_clone()?, id);
    if let Some(database) =
        field(&request, authenticated.db).filter(|database| !database.is_empty())
    {
        if let Err(error) = session.select_database(database) {
            return error.send(stream, sequence);
        }
    }
    send_ok(stream, sequence, session.status())?;

    let mut statements = statements::Statements::default();
    loop {
        let sequence = match read_message(stream, 0, MAX_REQUEST, &mut request) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        };
        if crate::shutdown::requested() {
            return Ok(());
        }
        match request.split_first() {
            Some((&1, [])) => return Ok(()),
            Some((&2, database)) => match session.select_database(database) {
                Ok(()) => send_ok(stream, sequence, session.status())?,
                Err(error) => error.send(stream, sequence)?,
            },
            Some((&14, [])) => send_ok(stream, sequence, session.status())?,
            Some((&3, query)) => execute_query(stream, sequence, &mut session, query, None)?,
            Some((&prepared::PREPARE, sql)) => statements.prepare(stream, sequence, &session, sql)?,
            Some((&prepared::EXECUTE, body)) => statements.execute(stream, sequence, &mut session, body)?,
            Some((&prepared::RESET, body)) => match statements.reset(body) {
                Ok(()) => send_ok(stream, sequence, session.status())?,
                Err(error) => error.send(stream, sequence)?,
            },
            Some((&prepared::CLOSE, body)) => statements.close(body),
            Some((&prepared::SEND_LONG_DATA, body)) => statements.long_data(body),
            _ => send_error(stream, sequence, 1047, b"08S01", b"Unknown command")?,
        }
        if request.capacity() > MAX_LOGIN {
            request = Vec::new();
        }
    }
}

/// Peek without consuming the next command or changing socket configuration.
pub(crate) fn closed(stream: &TcpStream) -> bool {
    // Observe a FIN even if the receive queue still holds another command.
    #[cfg(target_os = "linux")]
    let event = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let event = 0;
    let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: event, revents: 0 };
    // SAFETY: the socket and fd live through the nonblocking poll.
    if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents & (event | libc::POLLHUP | libc::POLLERR) != 0 {
        return true;
    }
    let mut byte = 0u8;
    // SAFETY: the socket and the one-byte destination live through the call.
    let read = unsafe {
        libc::recv(stream.as_raw_fd(), (&mut byte as *mut u8).cast(), 1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT)
    };
    if read >= 0 {
        read == 0
    } else {
        !matches!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
    }
}

fn execute_query(
    stream: &mut TcpStream, sequence: u8, session: &mut Session<'_>, sql: &[u8],
    parameters: Option<(&str, &[prepared::Parameter<'_>])>,
) -> io::Result<()> {
    let mut result = ResultWriter::new(stream, sequence, parameters.is_some());
    match session.query(sql, parameters, |status, columns, rows| result.rows(status, columns, rows)) {
        Ok(Reply::Ok(affected)) => send_affected(result.stream, result.sequence, session.status(), affected),
        Ok(Reply::Rows) => send_eof(result.stream, result.sequence, session.status()).map(|_| ()),
        Err(error) => error.send(result.stream, result.sequence),
    }
}

fn field(data: &[u8], (start, len): (i32, i32)) -> Option<&[u8]> {
    let start = usize::try_from(start).ok()?;
    let len = usize::try_from(len).ok()?;
    data.get(start..start.checked_add(len)?)
}

fn read_message(
    stream: &mut TcpStream,
    mut sequence: u8,
    maximum: usize,
    body: &mut Vec<u8>,
) -> io::Result<u8> {
    body.clear();
    loop {
        let mut header = [0; packet::HEADER_SIZE];
        stream.read_exact(&mut header)?;
        let size = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
        let start = body.len();
        if header[3] != sequence || size > maximum - start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MySQL packet",
            ));
        }
        body.try_reserve_exact(size).map_err(io::Error::other)?;
        body.resize(start + size, 0);
        stream.read_exact(&mut body[start..])?;
        sequence = sequence.wrapping_add(1);
        if size < packet::MAX_PAYLOAD {
            return Ok(sequence);
        }
    }
}

fn send_message(stream: &mut TcpStream, mut sequence: u8, payload: &[u8]) -> io::Result<u8> {
    let mut chunks = payload.chunks_exact(packet::MAX_PAYLOAD);
    let mut header = Vec::with_capacity(packet::HEADER_SIZE);
    for chunk in &mut chunks {
        header.clear();
        packet::write_header(&mut header, chunk.len(), sequence);
        stream.write_all(&header)?;
        stream.write_all(chunk)?;
        sequence = sequence.wrapping_add(1);
    }
    // Exact multiples and empty messages both terminate with an empty packet.
    let tail = chunks.remainder();
    header.clear();
    packet::write_header(&mut header, tail.len(), sequence);
    stream.write_all(&header)?;
    stream.write_all(tail)?;
    Ok(sequence.wrapping_add(1))
}

fn send_ok(stream: &mut TcpStream, sequence: u8, status: u16) -> io::Result<()> {
    let [lo, hi] = status.to_le_bytes();
    send_message(stream, sequence, &[0, 0, 0, lo, hi, 0, 0]).map(|_| ())
}

pub(crate) fn send_error(
    stream: &mut TcpStream,
    sequence: u8,
    code: u16,
    state: &[u8; 5],
    message: &[u8],
) -> io::Result<()> {
    let mut payload = vec![0xff];
    payload.extend_from_slice(&code.to_le_bytes());
    payload.push(b'#');
    payload.extend_from_slice(state);
    payload.extend_from_slice(message);
    send_message(stream, sequence, &payload).map(|_| ())
}

fn lenenc(out: &mut Vec<u8>, value: u64) {
    match value {
        0..=250 => out.push(value as u8),
        251..=0xffff => {
            out.push(0xfc);
            out.extend_from_slice(&(value as u16).to_le_bytes());
        }
        0x10000..=0xffffff => {
            out.push(0xfd);
            out.extend_from_slice(&value.to_le_bytes()[..3]);
        }
        _ => {
            out.push(0xfe);
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

fn field_bytes(out: &mut Vec<u8>, value: &[u8]) {
    lenenc(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn send_affected(
    stream: &mut TcpStream,
    sequence: u8,
    status: u16,
    affected: u64,
) -> io::Result<()> {
    let mut body = vec![0];
    lenenc(&mut body, affected);
    body.push(0);
    body.extend_from_slice(&status.to_le_bytes());
    body.extend_from_slice(&[0, 0]);
    send_message(stream, sequence, &body).map(|_| ())
}

struct ResultWriter<'a> {
    stream: &'a mut TcpStream,
    sequence: u8,
    started: bool,
    binary: bool,
    row: Vec<u8>,
}

impl<'a> ResultWriter<'a> {
    fn new(stream: &'a mut TcpStream, sequence: u8, binary: bool) -> Self {
        Self {
            stream,
            sequence,
            started: false,
            binary,
            row: Vec::new(),
        }
    }

    fn rows(
        &mut self,
        status: u16,
        columns: &[sql_engine::SelectColumn],
        rows: Vec<Vec<Value>>,
    ) -> Result<(), QueryError> {
        for row in rows {
            self.row.clear();
            if self.binary {
                binary_row(&mut self.row, columns, row)?;
            } else {
                for value in row {
                    match value {
                        Value::Null => self.row.push(0xfb),
                        Value::Signed(value) => {
                            field_bytes(&mut self.row, value.to_string().as_bytes())
                        }
                        Value::Unsigned(value) => {
                            field_bytes(&mut self.row, value.to_string().as_bytes())
                        }
                        Value::Decimal(value) => {
                            field_bytes(&mut self.row, value.to_sql_text().as_bytes())
                        }
                        Value::Text(value, _) | Value::Binary(value) => {
                            field_bytes(&mut self.row, &value)
                        }
                        _ => return Err(QueryError::Unsupported),
                    }
                }
            }
            self.begin(status, columns)?;
            self.sequence = send_message(self.stream, self.sequence, &self.row)?;
        }
        self.begin(status, columns)?;
        Ok(())
    }

    fn begin(&mut self, status: u16, columns: &[sql_engine::SelectColumn]) -> io::Result<()> {
        if !self.started {
            self.sequence = send_columns(self.stream, self.sequence, status, columns)?;
            self.started = true;
        }
        Ok(())
    }
}

fn send_columns(
    stream: &mut TcpStream,
    mut sequence: u8,
    status: u16,
    columns: &[sql_engine::SelectColumn],
) -> io::Result<u8> {
    let mut payload = Vec::new();
    lenenc(&mut payload, columns.len() as u64);
    sequence = send_message(stream, sequence, &payload)?;
    for column in columns {
        payload.clear();
        encode_column(&mut payload, column);
        sequence = send_message(stream, sequence, &payload)?;
    }
    send_eof(stream, sequence, status)
}

fn encode_column(payload: &mut Vec<u8>, column: &sql_engine::SelectColumn) {
    for value in [
        b"def".as_slice(),
        &column.database,
        &column.table,
        &column.original_table,
        &column.name,
        &column.original_name,
    ] {
        field_bytes(payload, value);
    }
    let mut decimals = 0;
    let (charset, size, ty, flags) = match column.descriptor.ty {
        sql_types::SqlType::Null => (63, 0, prepared::NULL, 0),
        sql_types::SqlType::Integer(kind) => {
            let unsigned = matches!(kind, sql_types::IntegerType::Unsigned(_));
            (63_u16, 20_u32, 8_u8, u16::from(unsigned) << 5)
        }
        sql_types::SqlType::Decimal(ty) => {
            decimals = ty.scale();
            let digits = (ty.precision() - decimals).max(1) + decimals;
            (63, u32::from(digits) + 1 + u32::from(decimals > 0), 246, 0)
        }
        sql_types::SqlType::Varchar(ty) | sql_types::SqlType::Char(ty) => {
            (45, ty.max_chars.saturating_mul(4), 253, 0)
        }
        sql_types::SqlType::Text(ty) => (45, ty.kind.max_bytes(), 252, 0),
        sql_types::SqlType::Blob(kind) => (63, kind.max_bytes(), 252, 128),
        sql_types::SqlType::Varbinary(ty) => (63, ty.max_bytes, 253, 128),
        _ => (45, 1024, 253, 0),
    };
    let flags = flags | u16::from(!column.descriptor.nullable);
    payload.push(0x0c);
    payload.extend_from_slice(&charset.to_le_bytes());
    payload.extend_from_slice(&size.to_le_bytes());
    payload.push(ty);
    payload.extend_from_slice(&flags.to_le_bytes());
    payload.extend_from_slice(&[decimals, 0, 0]);
}

fn binary_row(
    out: &mut Vec<u8>, columns: &[sql_engine::SelectColumn], row: Vec<Value>,
) -> Result<(), QueryError> {
    if row.len() != columns.len() {
        return Err(QueryError::InvalidRow);
    }
    let bitmap = (columns.len() + 2).div_ceil(8);
    out.resize(1 + bitmap, 0);
    for (slot, (column, value)) in columns.iter().zip(row).enumerate() {
        match (column.descriptor.ty, value) {
            (_, Value::Null) => {
                let bit = slot + 2;
                out[1 + bit / 8] |= 1 << (bit % 8);
            }
            (sql_types::SqlType::Integer(_), Value::Signed(value)) => out.extend_from_slice(&value.to_le_bytes()),
            (sql_types::SqlType::Integer(_), Value::Unsigned(value)) => out.extend_from_slice(&value.to_le_bytes()),
            (sql_types::SqlType::Decimal(_), Value::Decimal(value)) => {
                field_bytes(out, value.to_sql_text().as_bytes());
            }
            (sql_types::SqlType::Varchar(_) | sql_types::SqlType::Char(_) | sql_types::SqlType::Text(_)
                | sql_types::SqlType::Varbinary(_) | sql_types::SqlType::Blob(_),
                Value::Text(value, _) | Value::Binary(value)) => field_bytes(out, &value),
            _ => return Err(QueryError::Unsupported),
        }
    }
    Ok(())
}

fn send_eof(stream: &mut TcpStream, sequence: u8, status: u16) -> io::Result<u8> {
    let [lo, hi] = status.to_le_bytes();
    send_message(stream, sequence, &[0xfe, 0, 0, lo, hi])
}
