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
use std::time::Duration;

use crate::session::Session;
use engine_runtime::Instance;
use mysql_wire::{capability as caps, handshake, login, native_password, packet};

const CAPABILITIES: u32 = caps::CLIENT_PROTOCOL_41
    | caps::CLIENT_TRANSACTIONS
    | caps::CLIENT_SECURE_CONNECTION
    | caps::CLIENT_PLUGIN_AUTH
    | caps::CLIENT_CONNECT_ATTRS
    | caps::CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA;
const MAX_REQUEST: usize = 1024 * 1024;

pub(crate) fn serve(
    mut stream: TcpStream,
    instance: &Instance,
    id: u32,
    verifier: &[u8],
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut session = Session::new(instance);
    let scramble =
        native_password::fresh_challenge().ok_or_else(|| io::Error::other("generate challenge"))?;
    stream.write_all(&handshake::build_greeting(
        id,
        &scramble,
        b"8.0.0-seekdb",
        CAPABILITIES,
        session.status(),
    ))?;
    let mut request = Vec::new();
    read_packet(&mut stream, 1, &mut request)?;
    let authenticated = login::parse_login(&request, CAPABILITIES).is_some_and(|login| {
        field(&request, login.user) == Some(b"root")
            && field(&request, login.auth).is_some_and(|response| {
                native_password::password_matches(response, &scramble, verifier).unwrap_or(false)
            })
    });
    if !authenticated {
        return send_error(&mut stream, 2, 1045, b"28000", b"Access denied");
    }
    send_ok(&mut stream, 2, session.status())?;

    loop {
        match read_packet(&mut stream, 0, &mut request) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        }
        match request.split_first() {
            Some((&1, [])) => return Ok(()),
            Some((&14, [])) => send_ok(&mut stream, 1, session.status())?,
            Some((&3, query)) => match session.query(query) {
                Ok(()) => send_ok(&mut stream, 1, session.status())?,
                Err(error) => error.send(&mut stream)?,
            },
            _ => send_error(&mut stream, 1, 1047, b"08S01", b"Unknown command")?,
        }
    }
}

fn field(data: &[u8], (start, len): (i32, i32)) -> Option<&[u8]> {
    let start = usize::try_from(start).ok()?;
    let len = usize::try_from(len).ok()?;
    data.get(start..start.checked_add(len)?)
}

fn read_packet(stream: &mut TcpStream, sequence: u8, body: &mut Vec<u8>) -> io::Result<()> {
    let mut header = [0; packet::HEADER_SIZE];
    stream.read_exact(&mut header)?;
    let size = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
    if header[3] != sequence || size > MAX_REQUEST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid MySQL packet",
        ));
    }
    body.resize(size, 0);
    stream.read_exact(body)
}

fn send_packet(stream: &mut TcpStream, sequence: u8, payload: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(packet::HEADER_SIZE + payload.len());
    packet::write_header(&mut bytes, payload.len(), sequence);
    bytes.extend_from_slice(payload);
    stream.write_all(&bytes)
}

fn send_ok(stream: &mut TcpStream, sequence: u8, status: u16) -> io::Result<()> {
    let [lo, hi] = status.to_le_bytes();
    send_packet(stream, sequence, &[0, 0, 0, lo, hi, 0, 0])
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
    send_packet(stream, sequence, &payload)
}
