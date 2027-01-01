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

//! Unified client transport shared between asynchronous pgwire framing and
//! synchronous row/COPY streaming plus execution-time disconnect probes.

use std::io::{self, BufRead, IoSlice, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pgwire::tokio::server::{negotiate_tls, MaybeTls, PgWireMessageServerCodec};
use pgwire::tokio::tokio_rustls::rustls::ServerConnection;
use pgwire::tokio::TlsAcceptor;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::{Framed, FramedParts};

use super::session::Prepared;

const TLS_RECORD_CHUNK: usize = 16 * 1024;
/// Bounded read-ahead capacity for pipelined plaintext decrypted while a
/// synchronous query probes for a TLS `close_notify` disconnect. Once full,
/// further TLS records remain unread in the kernel socket buffer (applying TCP
/// backpressure without cancelling healthy pipelines).
const READ_AHEAD_LIMIT: usize = 1024 * 1024;
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) type Socket = Framed<Stream, PgWireMessageServerCodec<Prepared>>;

struct TlsSession {
    conn: ServerConnection,
    read_ahead: BytesMut,
}

/// Synchronous handle used for streamed result rows, `COPY TO STDOUT`, and
/// disconnect detection while SQL executes on the worker thread.
pub(super) struct Transport {
    socket: Arc<TcpStream>,
    tls: Option<Mutex<TlsSession>>,
}

/// Complete PostgreSQL `SSLRequest` / `GSSENCRequest` / direct ALPN negotiation.
/// Returns `Ok(None)` when the peer initiates direct TLS while TLS is disabled.
pub(super) async fn negotiate(
    socket: Arc<TcpStream>,
    acceptor: Option<TlsAcceptor>,
) -> io::Result<Option<(Arc<Transport>, Socket)>> {
    let stream = tokio::net::TcpStream::from_std(socket.try_clone()?)?;
    let Some(negotiated) = negotiate_tls::<Prepared>(stream, acceptor).await? else {
        return Ok(None);
    };
    let old = negotiated.into_parts();
    let (transport, stream) = match old.io {
        MaybeTls::Plain(io) => (
            Arc::new(Transport { socket, tls: None }),
            Stream::Plain(io),
        ),
        MaybeTls::Tls(tls_stream) => {
            let (io, conn) = tls_stream.into_inner();
            let transport = Arc::new(Transport {
                socket,
                tls: Some(Mutex::new(TlsSession {
                    conn,
                    read_ahead: BytesMut::new(),
                })),
            });
            (
                Arc::clone(&transport),
                Stream::Tls {
                    io,
                    transport,
                },
            )
        }
        _ => return Err(io::Error::from(io::ErrorKind::Unsupported)),
    };
    let mut parts = FramedParts::new(stream, old.codec);
    parts.read_buf = old.read_buf;
    parts.write_buf = old.write_buf;
    Ok(Some((transport, Framed::from_parts(parts))))
}

impl Transport {
    fn lock_tls(&self) -> MutexGuard<'_, TlsSession> {
        self.tls
            .as_ref()
            .expect("TLS state missing on encrypted transport")
            .lock()
            .expect("TLS transport lock poisoned")
    }

    pub(super) fn abort(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        self.write_bytes(frame).inspect_err(|_| {
            // Neither row output nor COPY can follow a partial frame with ErrorResponse.
            self.abort();
        })
    }

    fn write_bytes(&self, mut frame: &[u8]) -> io::Result<()> {
        if self.tls.is_none() {
            return self.write_loop(|mut socket| {
                if frame.is_empty() {
                    return Ok(None);
                }
                let written = socket.write(frame)?;
                frame = &frame[written..];
                Ok(Some(written))
            });
        }
        let mut tls = self.lock_tls();
        let conn = &mut tls.conn;
        self.write_loop(|mut socket| {
            // Drain ciphertext before feeding the next bounded plaintext slice so
            // multi-megabyte results never accumulate unboundedly in rustls buffers.
            if !frame.is_empty() && !conn.wants_write() {
                let slice = &frame[..frame.len().min(TLS_RECORD_CHUNK)];
                let accepted = conn.writer().write(slice)?;
                if accepted == 0 {
                    return Ok(Some(0));
                }
                frame = &frame[accepted..];
            }
            if conn.wants_write() {
                conn.write_tls(&mut socket).map(Some)
            } else {
                Ok(None)
            }
        })
    }

    fn write_loop(
        &self,
        mut step: impl FnMut(&TcpStream) -> io::Result<Option<usize>>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            if crate::shutdown::requested() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match step(&self.socket) {
                Ok(None) => return Ok(()),
                Ok(Some(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Some(_)) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let millis = remaining.as_millis().clamp(1, 100) as i32;
                    crate::socket_wait::writable(&self.socket, millis)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Non-destructively check whether the client disconnected while a query runs.
    pub(super) fn closed(&self) -> bool {
        #[cfg(target_os = "linux")]
        if crate::socket_wait::peer_hung_up(&self.socket) {
            return true;
        }
        if let Some(tls) = &self.tls {
            return tls
                .try_lock()
                .is_ok_and(|mut conn| self.tls_closed(&mut conn));
        }
        match self.socket.peek(&mut [0; 1]) {
            Ok(n) => n == 0,
            Err(error) => !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ),
        }
    }

    /// Encrypted peers send a TLS `close_notify` alert before TCP FIN, which
    /// looks like unread data to `peek()`. Decrypt arriving TLS records and
    /// spill pipelined commands into `tls.read_ahead` (up to `READ_AHEAD_LIMIT`)
    /// so `close_notify` behind >16 KiB of pipelined SQL is observed immediately
    /// while preserving exact FIFO command order for `pgwire`.
    fn tls_closed(&self, tls: &mut TlsSession) -> bool {
        loop {
            if spill_read_ahead(tls).is_err() {
                return true;
            }
            match read_tls_packets(&mut tls.conn, &mut &*self.socket) {
                Ok(true) => {}
                Ok(false) => return true,
                // Once both `read_ahead` (1 MiB) and rustls's internal plaintext
                // buffer (16 KiB) are full, rustls returns `ErrorKind::Other`;
                // keep the healthy pipeline alive under TCP backpressure.
                Err(error) => {
                    if tls.conn.wants_write() {
                        let _ = tls.conn.write_tls(&mut &*self.socket);
                    }
                    return !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::Other
                    );
                }
            }
        }
    }
}

fn spill_read_ahead(tls: &mut TlsSession) -> io::Result<()> {
    while tls.read_ahead.len() < READ_AHEAD_LIMIT {
        let budget = READ_AHEAD_LIMIT - tls.read_ahead.len();
        let mut reader = tls.conn.reader();
        match reader.fill_buf() {
            Ok([]) => break,
            Ok(chunk) => {
                let count = chunk.len().min(budget);
                tls.read_ahead.extend_from_slice(&chunk[..count]);
                reader.consume(count);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Read and process available TLS records. Returns `Ok(false)` once the peer has closed.
fn read_tls_packets(conn: &mut ServerConnection, io: &mut impl Read) -> io::Result<bool> {
    let eof = conn.read_tls(io)? == 0;
    let state = conn
        .process_new_packets()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(!eof && !state.peer_has_closed())
}

/// Asynchronous stream side consumed by `pgwire`'s `Framed` codec.
pub(super) enum Stream {
    Plain(tokio::net::TcpStream),
    Tls {
        io: tokio::net::TcpStream,
        transport: Arc<Transport>,
    },
}

struct TokioNonblocking<'a>(&'a tokio::net::TcpStream);

impl Read for TokioNonblocking<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }
}

impl Write for TokioNonblocking<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.0.try_write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn poll_flush_tls(
    conn: &mut ServerConnection,
    io: &tokio::net::TcpStream,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while conn.wants_write() {
        ready!(io.poll_write_ready(cx))?;
        match conn.write_tls(&mut TokioNonblocking(io)) {
            Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Poll::Ready(Err(error)),
        }
    }
    Poll::Ready(Ok(()))
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let (io, transport) = match self.get_mut() {
            Self::Plain(io) => return Pin::new(io).poll_read(cx, buf),
            Self::Tls { io, transport } => (&*io, transport),
        };
        let mut tls = transport.lock_tls();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            // Drain `read_ahead` first to preserve exact FIFO order for commands
            // decrypted during `closed()`, then drain `tls.conn.reader()` via
            // `BufRead` + `put_slice` so `ReadBuf`'s unused tail is never zeroed.
            let mut copied = false;
            if !tls.read_ahead.is_empty() {
                let count = tls.read_ahead.len().min(buf.remaining());
                let front = tls.read_ahead.split_to(count);
                buf.put_slice(&front);
                if tls.read_ahead.is_empty() && tls.read_ahead.capacity() > 4 * TLS_RECORD_CHUNK {
                    tls.read_ahead = BytesMut::new();
                }
                copied = true;
            }
            while buf.remaining() > 0 {
                let mut reader = tls.conn.reader();
                match reader.fill_buf() {
                    Ok([]) => return Poll::Ready(Ok(())),
                    Ok(chunk) => {
                        let count = chunk.len().min(buf.remaining());
                        buf.put_slice(&chunk[..count]);
                        reader.consume(count);
                        copied = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) if copied => return Poll::Ready(Ok(())),
                    Err(error) => return Poll::Ready(Err(error)),
                }
            }
            if copied {
                return Poll::Ready(Ok(()));
            }

            ready!(io.poll_read_ready(cx))?;
            let result = read_tls_packets(&mut tls.conn, &mut TokioNonblocking(io));
            if tls.conn.wants_write() {
                let _ = tls.conn.write_tls(&mut TokioNonblocking(io));
            }
            match result {
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_write(cx, buf),
            Self::Tls { io, transport } => {
                let mut tls = transport.lock_tls();
                ready!(poll_flush_tls(&mut tls.conn, io, cx))?;
                Poll::Ready(tls.conn.writer().write(buf))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_flush(cx),
            Self::Tls { io, transport } => poll_flush_tls(&mut transport.lock_tls().conn, io, cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_shutdown(cx),
            Self::Tls { io, transport } => {
                {
                    let mut tls = transport.lock_tls();
                    tls.conn.send_close_notify();
                    ready!(poll_flush_tls(&mut tls.conn, io, cx))?;
                }
                Pin::new(io).poll_shutdown(cx)
            }
        }
    }
}
