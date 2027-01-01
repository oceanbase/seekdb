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

//! Configurable TLS termination and shared synchronous/async transport for PostgreSQL connections.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use variables::{Key, Settings};

const SSL_REQUEST_CODE: u32 = 80877103;
const GSS_ENC_REQUEST_CODE: u32 = 80877104;
const DIRECT_TLS_FIRST_BYTE: u8 = 0x16;
const POSTGRESQL_ALPN: &[u8] = b"postgresql";

pub(super) struct Config {
    server: Arc<ServerConfig>,
    pub(super) required: bool,
}

impl Config {
    pub(super) fn load(settings: &Settings) -> io::Result<Option<Self>> {
        let enabled = settings.boolean(Key::Ssl);
        let required = settings.boolean(Key::SslRequired);
        if required && !enabled {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ssl_required requires ssl to be enabled",
            ));
        }
        if !enabled {
            return Ok(None);
        }
        let cert_path = settings.text(Key::SslCertFile);
        let key_path = settings.text(Key::SslKeyFile);
        if cert_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ssl_cert_file must be set when ssl is enabled",
            ));
        }
        if key_path.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ssl_key_file must be set when ssl is enabled",
            ));
        }

        let cert_file = open_regular_file(Path::new(cert_path), false, "TLS certificate file")?;
        let certs = CertificateDer::pem_reader_iter(&mut BufReader::new(cert_file))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "failed to parse TLS certificate file"))?;
        if certs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS certificate file contains no certificates",
            ));
        }

        let key_file = open_regular_file(Path::new(key_path), true, "TLS private key file")?;
        let key = PrivateKeyDer::from_pem_reader(&mut BufReader::new(key_file))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "failed to parse TLS private key file"))?;

        // pgwire enables the ring backend; keep using the same provider.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "failed to configure TLS protocol versions"))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "TLS certificate and private key do not match or are invalid"))?;
        server.alpn_protocols = vec![POSTGRESQL_ALPN.to_vec()];
        Ok(Some(Self {
            server: Arc::new(server),
            required,
        }))
    }
}

fn open_regular_file(path: &Path, private_key: bool, label: &str) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(path, OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())
            .map_err(|error| io::Error::new(error.kind(), format!("cannot open {label} '{}': {error}", path.display())))?;
        File::from(fd)
    };
    #[cfg(windows)]
    let file = File::open(path)
        .map_err(|error| io::Error::new(error.kind(), format!("cannot open {label} '{}': {error}", path.display())))?;

    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} '{}' must be a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    if private_key {
        use std::os::unix::fs::MetadataExt;
        let uid = metadata.uid();
        // SAFETY: geteuid() is infallible and has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let mode = metadata.mode() & 0o777;
        if uid == euid {
            if mode & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{label} '{}' has group or world access (mode {:04o}); permissions must be u=rw (0600) or less",
                        path.display(),
                        mode
                    ),
                ));
            }
        } else if uid == 0 {
            if mode & 0o027 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{label} '{}' owned by root must not allow group write or world access (mode {:04o})",
                        path.display(),
                        mode
                    ),
                ));
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{label} '{}' must be owned by the server user or root", path.display()),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = private_key;
    Ok(file)
}

pub(super) struct Negotiated {
    pub(super) transport: Transport,
    pub(super) is_tls: bool,
    pub(super) sni: Option<String>,
}

pub(super) async fn negotiate(
    mut stream: tokio::net::TcpStream,
    probe: Arc<TcpStream>,
    tls: Option<&Config>,
) -> io::Result<Option<Negotiated>> {
    loop {
        let mut first = [0u8; 1];
        if stream.read(&mut first).await? == 0 {
            return Ok(None);
        }
        if first[0] == DIRECT_TLS_FIRST_BYTE {
            let Some(tls) = tls else {
                return Ok(None);
            };
            return accept_tls(stream, probe, vec![first[0]], tls, true).await;
        }
        let mut header = [0u8; 8];
        header[0] = first[0];
        if stream.read_exact(&mut header[1..]).await.is_err() {
            return Ok(None);
        }
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let code = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        if length == 8 && code == SSL_REQUEST_CODE {
            if let Some(tls) = tls {
                // Reject plaintext pipelined behind SSLRequest (CVE-2021-23214).
                if matches!(probe.peek(&mut [0u8; 1]), Ok(n) if n > 0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "received unencrypted data after SSL request",
                    ));
                }
                stream.write_all(b"S").await?;
                return accept_tls(stream, probe, Vec::new(), tls, false).await;
            }
            stream.write_all(b"N").await?;
            continue;
        }
        if length == 8 && code == GSS_ENC_REQUEST_CODE {
            stream.write_all(b"N").await?;
            continue;
        }
        return Ok(Some(Negotiated {
            transport: Transport::plain(stream, probe, header.to_vec()),
            is_tls: false,
            sni: None,
        }));
    }
}

async fn accept_tls(
    stream: tokio::net::TcpStream,
    probe: Arc<TcpStream>,
    prefix: Vec<u8>,
    tls: &Config,
    direct: bool,
) -> io::Result<Option<Negotiated>> {
    let mut conn = ServerConnection::new(Arc::clone(&tls.server))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut offset = 0;
    while conn.is_handshaking() || conn.wants_write() {
        while conn.wants_write() {
            stream.writable().await?;
            match conn.write_tls(&mut TryStream(&stream)) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        if !conn.is_handshaking() {
            break;
        }
        if conn.wants_read() {
            let n = if offset < prefix.len() {
                let mut reader = io::Cursor::new(&prefix[offset..]);
                let read = conn.read_tls(&mut reader)?;
                offset += read;
                read
            } else {
                stream.readable().await?;
                match conn.read_tls(&mut TryStream(&stream)) {
                    Ok(n) => n,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TLS handshake terminated prematurely",
                ));
            }
            if let Err(error) = conn.process_new_packets() {
                // Best-effort flush of any fatal TLS alert before closing.
                while conn.wants_write() {
                    if !matches!(conn.write_tls(&mut TryStream(&stream)), Ok(n) if n > 0) {
                        break;
                    }
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
        }
    }
    if direct && conn.alpn_protocol() != Some(POSTGRESQL_ALPN) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "direct TLS connection missing postgresql ALPN negotiation",
        ));
    }
    let sni = conn.server_name().map(str::to_owned);
    Ok(Some(Negotiated {
        transport: Transport::tls(stream, probe, conn),
        is_tls: true,
        sni,
    }))
}

#[derive(Clone)]
pub(super) struct Transport {
    inner: Arc<Mutex<TransportInner>>,
    peer: Arc<TcpStream>,
}

enum TransportInner {
    Plain {
        stream: tokio::net::TcpStream,
        prefix: Vec<u8>,
        offset: usize,
    },
    Tls {
        stream: tokio::net::TcpStream,
        conn: Box<ServerConnection>,
        eof: bool,
        close_sent: bool,
    },
}

impl Transport {
    fn plain(stream: tokio::net::TcpStream, peer: Arc<TcpStream>, prefix: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TransportInner::Plain {
                stream,
                prefix,
                offset: 0,
            })),
            peer,
        }
    }

    fn tls(stream: tokio::net::TcpStream, peer: Arc<TcpStream>, conn: ServerConnection) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TransportInner::Tls {
                stream,
                conn: Box::new(conn),
                eof: false,
                close_sent: false,
            })),
            peer,
        }
    }

    pub(super) fn async_handle(&self) -> AsyncTransport {
        AsyncTransport(self.clone())
    }

    pub(super) fn shutdown(&self) {
        let _ = self.peer.shutdown(Shutdown::Both);
    }

    pub(super) fn write_all(&self, mut frame: &[u8]) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        // SQL output callbacks run synchronously on the connection's current-thread
        // runtime. If Tokio try_write observes WouldBlock, its cached readiness
        // is cleared until that reactor runs again. Raw polling alone cannot
        // refresh the cache. Write on the nonblocking std descriptor instead;
        // it refers to the same socket, and the transport mutex serializes these
        // writes (including TLS records) with every async protocol operation.
        let mut peer = self.peer.as_ref();
        match &mut *inner {
            TransportInner::Plain { .. } => {
                while !frame.is_empty() {
                    if crate::shutdown::requested() {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                    match peer.write(frame) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(written) => frame = &frame[written..],
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            wait_writable(&self.peer, deadline)?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            TransportInner::Tls { conn, .. } => {
                while !frame.is_empty() || conn.wants_write() {
                    if !frame.is_empty() {
                        let written = conn.writer().write(frame)?;
                        frame = &frame[written..];
                    }
                    while conn.wants_write() {
                        if crate::shutdown::requested() {
                            return Err(io::ErrorKind::BrokenPipe.into());
                        }
                        match conn.write_tls(&mut peer) {
                            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                wait_writable(&self.peer, deadline)?;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn wait_writable(peer: &TcpStream, deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let millis = remaining.as_millis().clamp(1, 100) as i32;
    crate::socket_wait::writable(peer, millis)
}

pub(super) struct AsyncTransport(Transport);

impl AsyncRead for AsyncTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut inner = self.0.inner.lock().unwrap();
        match &mut *inner {
            TransportInner::Plain {
                stream,
                prefix,
                offset,
            } => {
                if *offset < prefix.len() {
                    let count = (prefix.len() - *offset).min(buf.remaining());
                    buf.put_slice(&prefix[*offset..*offset + count]);
                    *offset += count;
                    return Poll::Ready(Ok(()));
                }
                Pin::new(stream).poll_read(cx, buf)
            }
            TransportInner::Tls {
                stream,
                conn,
                eof,
                ..
            } => loop {
                if conn.wants_write() {
                    match poll_flush_tls(stream, conn, cx) {
                        Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                        Poll::Ready(Ok(())) | Poll::Pending => {}
                    }
                }
                match conn.reader().read(buf.initialize_unfilled()) {
                    Ok(0) => {
                        *eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    Ok(n) => {
                        buf.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if *eof {
                            return Poll::Ready(Ok(()));
                        }
                        match stream.poll_read_ready(cx) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                            Poll::Ready(Ok(())) => match conn.read_tls(&mut TryStream(stream)) {
                                Ok(0) => *eof = true,
                                Ok(_) => {
                                    conn.process_new_packets()
                                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                                }
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                                Err(error) => return Poll::Ready(Err(error)),
                            },
                        }
                    }
                    Err(error) => return Poll::Ready(Err(error)),
                }
            },
        }
    }
}

impl AsyncWrite for AsyncTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut inner = self.0.inner.lock().unwrap();
        match &mut *inner {
            TransportInner::Plain { stream, .. } => Pin::new(stream).poll_write(cx, buf),
            TransportInner::Tls { stream, conn, .. } => {
                if buf.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                let written = conn.writer().write(buf)?;
                match poll_flush_tls(stream, conn, cx) {
                    Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) | Poll::Pending => Poll::Ready(Ok(written)),
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inner = self.0.inner.lock().unwrap();
        match &mut *inner {
            TransportInner::Plain { stream, .. } => Pin::new(stream).poll_flush(cx),
            TransportInner::Tls { stream, conn, .. } => poll_flush_tls(stream, conn, cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inner = self.0.inner.lock().unwrap();
        match &mut *inner {
            TransportInner::Plain { stream, .. } => Pin::new(stream).poll_shutdown(cx),
            TransportInner::Tls {
                stream,
                conn,
                close_sent,
                ..
            } => {
                if !*close_sent {
                    conn.send_close_notify();
                    *close_sent = true;
                }
                match poll_flush_tls(stream, conn, cx) {
                    Poll::Ready(Ok(())) => Pin::new(stream).poll_shutdown(cx),
                    other => other,
                }
            }
        }
    }
}

fn poll_flush_tls(
    stream: &tokio::net::TcpStream,
    conn: &mut ServerConnection,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while conn.wants_write() {
        match conn.write_tls(&mut TryStream(stream)) {
            Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match stream.poll_write_ready(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) => {}
                }
            }
            Err(error) => return Poll::Ready(Err(error)),
        }
    }
    Poll::Ready(Ok(()))
}

struct TryStream<'a>(&'a tokio::net::TcpStream);

impl Read for TryStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }
}

impl Write for TryStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
