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

//! One negotiated client connection with two users. pgwire reads and writes
//! protocol messages asynchronously. SQL execution writes rows and COPY data
//! synchronously and probes for a disconnect. Both go through the same TLS state,
//! so nothing bypasses the encryption or reorders records.
use std::io::{self, IoSlice, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use pgwire::tokio::server::{negotiate_tls, MaybeTls, PgWireMessageServerCodec};
use pgwire::tokio::tokio_rustls::rustls::ServerConnection;
use pgwire::tokio::TlsAcceptor;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::{Framed, FramedParts};

use super::session::Prepared;

pub(super) type Socket = Framed<Stream, PgWireMessageServerCodec<Prepared>>;

/// Synchronous side of the connection. It never exposes the raw socket.
pub(super) struct Connection {
    socket: Arc<TcpStream>,
    tls: Option<Mutex<ServerConnection>>,
}

/// Answer SSLRequest and GSSENCRequest and finish the TLS handshake. `None` means
/// that the client started a handshake while TLS is disabled.
///
/// pgwire rejects bytes that arrived in plaintext behind an SSLRequest.
pub(super) async fn negotiate(
    socket: Arc<TcpStream>,
    acceptor: Option<TlsAcceptor>,
) -> io::Result<Option<(Arc<Connection>, Socket)>> {
    // Tokio takes ownership of one descriptor. Synchronous writes, disconnect
    // probes and listener shutdown all share the original socket.
    let stream = tokio::net::TcpStream::from_std(socket.try_clone()?)?;
    let Some(negotiated) = negotiate_tls(stream, acceptor).await? else {
        return Ok(None);
    };
    let old = negotiated.into_parts();
    let (connection, stream) = match old.io {
        MaybeTls::Plain(io) => (
            Arc::new(Connection { socket, tls: None }),
            Stream::Plain(io),
        ),
        MaybeTls::Tls(stream) => {
            let (io, tls) = stream.into_inner();
            let connection = Arc::new(Connection {
                socket,
                tls: Some(Mutex::new(tls)),
            });
            (Arc::clone(&connection), Stream::Tls { io, connection })
        }
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    let mut parts = FramedParts::new(stream, old.codec);
    parts.read_buf = old.read_buf;
    parts.write_buf = old.write_buf;
    Ok(Some((connection, Framed::from_parts(parts))))
}

impl Connection {
    fn tls(&self) -> MutexGuard<'_, ServerConnection> {
        self.tls
            .as_ref()
            .expect("encrypted connection")
            .lock()
            .expect("TLS connection lock poisoned")
    }

    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        self.write_bytes(frame).inspect_err(|_| {
            // Neither row output nor COPY can follow a partial frame with ErrorResponse.
            let _ = self.socket.shutdown(Shutdown::Both);
        })
    }

    fn write_bytes(&self, mut frame: &[u8]) -> io::Result<()> {
        if self.tls.is_none() {
            return self.send(|mut socket| {
                if frame.is_empty() {
                    return Ok(None);
                }
                let written = socket.write(frame)?;
                frame = &frame[written..];
                Ok(Some(written))
            });
        }
        let mut tls = self.tls();
        self.send(|mut socket| {
            // Encrypt the next chunk only after the previous one has left, so a
            // slow reader never makes the connection buffer the whole frame.
            if !frame.is_empty() && !tls.wants_write() {
                let accepted = tls.writer().write(frame)?;
                if accepted == 0 {
                    return Ok(Some(0));
                }
                frame = &frame[accepted..];
            }
            tls.wants_write()
                .then(|| tls.write_tls(&mut socket))
                .transpose()
        })
    }

    /// Repeat a nonblocking write until it reports `None`, which means it has
    /// nothing left to send. A blocked client gets 30 seconds per frame.
    fn send(
        &self,
        mut write: impl FnMut(&TcpStream) -> io::Result<Option<usize>>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match write(&self.socket) {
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
            if crate::shutdown::requested() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
    }

    /// Check for a disconnect without losing the next command or changing
    /// socket configuration. Runs only while a statement executes.
    pub(super) fn closed(&self) -> bool {
        // On Linux observe a FIN even with another command in the receive queue.
        #[cfg(target_os = "linux")]
        if crate::socket_wait::peer_hung_up(&self.socket) {
            return true;
        }
        if let Some(tls) = &self.tls {
            // A blocked writer holds the lock and notices the disconnect itself.
            return tls
                .try_lock()
                .is_ok_and(|mut tls| self.tls_closed(&mut tls));
        }
        // serve() sets nonblocking mode before cloning the socket.
        match self.socket.peek(&mut [0; 1]) {
            Ok(n) => n == 0,
            Err(error) => !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ),
        }
    }

    /// A TLS client announces its disconnect in an encrypted alert, so a plain
    /// peek sees pending data instead of the end of the stream. Decrypt what has
    /// arrived. The reader finds pipelined commands in the TLS state before it
    /// waits for the socket again.
    fn tls_closed(&self, tls: &mut ServerConnection) -> bool {
        loop {
            match receive(tls, &mut &*self.socket) {
                Ok(true) => {}
                Ok(false) => return true,
                // rustls reports Other instead of reading while it holds more than
                // 16 KiB of unread commands.
                Err(error) => {
                    return !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::Other
                    )
                }
            }
        }
    }
}

/// Decrypt the next available bytes. `false` means that the peer has closed.
fn receive(tls: &mut ServerConnection, socket: &mut impl Read) -> io::Result<bool> {
    if tls.read_tls(socket)? == 0 {
        return Ok(false);
    }
    let state = tls
        .process_new_packets()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(!state.peer_has_closed())
}

/// Asynchronous side of the connection, used by pgwire.
pub(super) enum Stream {
    Plain(tokio::net::TcpStream),
    Tls {
        io: tokio::net::TcpStream,
        connection: Arc<Connection>,
    },
}

/// Lets rustls use a Tokio socket. `WouldBlock` clears its cached readiness.
struct Nonblocking<'a>(&'a tokio::net::TcpStream);

impl Read for Nonblocking<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buffer)
    }
}

impl Write for Nonblocking<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.try_write(buffer)
    }

    fn write_vectored(&mut self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
        self.0.try_write_vectored(buffers)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn poll_send(
    tls: &mut ServerConnection,
    io: &tokio::net::TcpStream,
    context: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while tls.wants_write() {
        ready!(io.poll_write_ready(context))?;
        match tls.write_tls(&mut Nonblocking(io)) {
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
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let (io, connection) = match self.get_mut() {
            Self::Plain(io) => return Pin::new(io).poll_read(context, buffer),
            Self::Tls { io, connection } => (&*io, connection),
        };
        let mut tls = connection.tls();
        loop {
            // Start with decrypted bytes: a disconnect probe may have drained the
            // socket already, and then no readiness event would follow.
            match tls.reader().read(buffer.initialize_unfilled()) {
                Ok(count) => {
                    buffer.advance(count);
                    return Poll::Ready(Ok(()));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
            ready!(io.poll_read_ready(context))?;
            match receive(&mut tls, &mut Nonblocking(io)) {
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => {
                    // Tell the client why its record was rejected, if possible.
                    let _ = tls.write_tls(&mut Nonblocking(io));
                    return Poll::Ready(Err(error));
                }
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_write(context, buffer),
            Self::Tls { io, connection } => {
                let mut tls = connection.tls();
                ready!(poll_send(&mut tls, io, context))?;
                Poll::Ready(tls.writer().write(buffer))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_flush(context),
            Self::Tls { io, connection } => poll_send(&mut connection.tls(), io, context),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_shutdown(context),
            Self::Tls { io, connection } => {
                {
                    let mut tls = connection.tls();
                    tls.send_close_notify();
                    ready!(poll_send(&mut tls, io, context))?;
                }
                Pin::new(io).poll_shutdown(context)
            }
        }
    }
}
