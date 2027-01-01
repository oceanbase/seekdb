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

//! One client connection, plaintext or TLS.
//!
//! pgwire reads and writes it asynchronously. The synchronous executor streams
//! rows through `Output`. Both ends share one TLS session, so records keep their
//! order and no backend message can bypass encryption.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use pgwire::tokio::server::MaybeTls;
use pgwire::tokio::tokio_rustls::rustls::crypto::ring;
use pgwire::tokio::tokio_rustls::rustls::pki_types::pem::{self, PemObject};
use pgwire::tokio::tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use pgwire::tokio::tokio_rustls::rustls::{ServerConfig, ServerConnection};
use pgwire::tokio::TlsAcceptor;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use variables::{Key, Settings};

/// Build the listener's TLS configuration, or `None` when `ssl` is off.
/// The server must not start with an incomplete or unusable configuration.
pub(crate) fn acceptor(settings: &Settings) -> io::Result<Option<TlsAcceptor>> {
    if !settings.boolean(Key::Ssl) {
        if settings.boolean(Key::SslRequired) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ssl_required needs ssl=on"));
        }
        return Ok(None);
    }
    let chain = load(settings, Key::SslCertFile, |path| {
        let mut pem = Vec::new();
        open_regular(path)?.read_to_end(&mut pem)?;
        let chain = CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(pem_error)?;
        if chain.is_empty() {
            return Err(io::Error::other("no PEM certificate found"));
        }
        Ok(chain)
    })?;
    let key = load(settings, Key::SslKeyFile, |path| {
        let mut file = open_regular(path)?;
        check_key_access(&file)?;
        let mut pem = Vec::new();
        file.read_to_end(&mut pem)?;
        PrivateKeyDer::from_pem_slice(&pem).map_err(pem_error)
    })?;
    #[expect(deprecated, reason = "pgwire already links ring; it only lacks post-quantum key exchange")]
    let provider = ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|error| io::Error::other(format!("ssl_cert_file and ssl_key_file: {error}")))?;
    // Clients that skip SSLRequest must select the PostgreSQL protocol by ALPN.
    config.alpn_protocols = vec![b"postgresql".to_vec()];
    Ok(Some(Arc::new(config).into()))
}

fn load<T>(settings: &Settings, key: Key, read: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let path = settings.text(key);
    read(Path::new(path))
        .map_err(|error| io::Error::new(error.kind(), format!("{} {path}: {error}", key.name())))
}

// The parser's own messages quote the file, which may be a private key.
fn pem_error(error: pem::Error) -> io::Error {
    io::Error::other(match error {
        pem::Error::NoItemsFound => "no unencrypted PEM private key found",
        _ => "malformed PEM",
    })
}

// Opening a FIFO would otherwise block startup until a writer appears.
fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

// As in PostgreSQL, only the server's user or root may own the key, because its
// owner can replace it. A key owned by root may be readable by its group.
#[cfg(unix)]
fn check_key_access(file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    if metadata.uid() != 0 && metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private key must be owned by the user running the server or by root",
        ));
    }
    let denied = if metadata.uid() == 0 { 0o037 } else { 0o077 };
    if metadata.mode() & denied != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private key has group or world access; use mode 0600, or 0640 if owned by root",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn check_key_access(_: &File) -> io::Result<()> {
    Ok(())
}

/// The stream pgwire owns. Each poll holds the lock only while it runs.
pub(super) struct Stream(Arc<Mutex<MaybeTls>>);

impl Stream {
    fn lock(&self) -> MutexGuard<'_, MaybeTls> {
        self.0.lock().unwrap()
    }
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.lock()).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.lock()).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.lock()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.lock()).poll_shutdown(cx)
    }
}

/// Synchronous writer for the thread that runs SQL. It bypasses Tokio because
/// the runtime cannot report readiness while the executor occupies its thread.
pub(super) struct Output {
    socket: Arc<TcpStream>,
    stream: Arc<Mutex<MaybeTls>>,
}

/// Share a negotiated stream between pgwire and the synchronous executor.
pub(super) fn split(stream: MaybeTls, socket: Arc<TcpStream>) -> (Stream, Output) {
    let stream = Arc::new(Mutex::new(stream));
    (Stream(Arc::clone(&stream)), Output { socket, stream })
}

impl Output {
    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut stream = self.stream.lock().unwrap();
        let result = match &mut *stream {
            MaybeTls::Tls(tls) => write_tls(&self.socket, tls.get_mut().1, frame),
            _ => write_bytes(&self.socket, frame),
        };
        result.inspect_err(|_| {
            // Neither row output nor COPY can follow a partial frame with ErrorResponse.
            let _ = self.socket.shutdown(Shutdown::Both);
        })
    }
}

fn write_bytes(mut socket: &TcpStream, mut frame: &[u8]) -> io::Result<()> {
    let deadline = Deadline::start();
    while !frame.is_empty() {
        let written = deadline.write(socket, || socket.write(frame))?;
        frame = &frame[written..];
    }
    Ok(())
}

fn write_tls(mut socket: &TcpStream, session: &mut ServerConnection, mut frame: &[u8]) -> io::Result<()> {
    let deadline = Deadline::start();
    // rustls accepts a bounded amount of plaintext. Drain its records before
    // adding more, starting with any that pgwire left behind.
    while !frame.is_empty() || session.wants_write() {
        let accepted = session.writer().write(frame)?;
        frame = &frame[accepted..];
        while session.wants_write() {
            deadline.write(socket, || session.write_tls(&mut socket))?;
        }
    }
    Ok(())
}

struct Deadline(Instant);

impl Deadline {
    fn start() -> Self {
        Self(Instant::now() + Duration::from_secs(30))
    }

    /// Retry one write until it makes progress, the server stops or time runs out.
    fn write(&self, socket: &TcpStream, mut write: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
        loop {
            if crate::shutdown::requested() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match write() {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => return Ok(written),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = self.0.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let millis = remaining.as_millis().clamp(1, 100) as i32;
                    crate::socket_wait::writable(socket, millis)?;
                }
                Err(error) => return Err(error),
            }
        }
    }
}
