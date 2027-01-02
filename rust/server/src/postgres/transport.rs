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

//! pgwire and the synchronous executor take turns writing on one worker.
//! Keep the negotiated stream (including the rustls record state) shared.
//! Do not queue an entire SQL result while waiting for the executor to return.

use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use pgwire::api::ClientInfo;
use pgwire::error::{ErrorInfo, PgWireError};
use pgwire::tokio::server::{negotiate_tls, process_error, MaybeTls, PgWireMessageServerCodec};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::{Framed, FramedParts};

use super::{Prepared, TlsConfig};

pub(super) type Socket = Framed<Transport, PgWireMessageServerCodec<Prepared>>;

#[derive(Clone)]
pub(super) struct Transport(Arc<Mutex<MaybeTls>>);

pub(super) struct Output {
    socket: Arc<TcpStream>,
    transport: Transport,
}

pub(super) async fn negotiate(
    socket: Arc<TcpStream>,
    config: &TlsConfig,
) -> io::Result<Option<(Socket, Output)>> {
    let stream = tokio::net::TcpStream::from_std(socket.try_clone()?)?;
    let Some(mut framed) = negotiate_tls::<Prepared>(stream, config.acceptor.clone()).await? else {
        return Ok(None);
    };
    if config.required && !framed.is_secure() {
        let error = ErrorInfo::new(
            "FATAL".into(),
            "28000".into(),
            "TLS connection required".into(),
        );
        process_error(&mut framed, PgWireError::UserError(Box::new(error)), true).await?;
        return Ok(None);
    }
    // Preserve any startup data already buffered by pgwire.
    let parts = framed.into_parts();
    let transport = Transport(Arc::new(Mutex::new(parts.io)));
    let mut shared = FramedParts::new(transport.clone(), parts.codec);
    shared.read_buf = parts.read_buf;
    shared.write_buf = parts.write_buf;
    Ok(Some((
        Framed::from_parts(shared),
        Output { socket, transport },
    )))
}

// The lock is only held during a poll, never across an await.
impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0.lock().unwrap()).poll_shutdown(cx)
    }
}

impl Output {
    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        self.send(frame).inspect_err(|_| {
            // Neither row output nor COPY can follow a partial frame with ErrorResponse.
            let _ = self.socket.shutdown(Shutdown::Both);
        })
    }

    fn send(&self, mut frame: &[u8]) -> io::Result<()> {
        let mut sink = Writer {
            socket: &self.socket,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        match &mut *self.transport.0.lock().unwrap() {
            MaybeTls::Plain(_) => sink.write_all(frame),
            MaybeTls::Tls(tls) => {
                let (_, connection) = tls.get_mut();
                loop {
                    while connection.wants_write() {
                        if connection.write_tls(&mut sink)? == 0 {
                            return Err(io::ErrorKind::WriteZero.into());
                        }
                    }
                    if frame.is_empty() {
                        return Ok(());
                    }
                    // Drain each bounded rustls buffer before accepting more rows.
                    let count = connection.writer().write(frame)?;
                    if count == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    frame = &frame[count..];
                }
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}

struct Writer<'a> {
    socket: &'a TcpStream,
    deadline: Instant,
}

impl Write for Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            if crate::shutdown::requested() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match self.socket.write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = self.deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    crate::socket_wait::writable(
                        self.socket,
                        remaining.as_millis().clamp(1, 100) as i32,
                    )?;
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
