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

//! Startup loading and validation for server-side PostgreSQL TLS credentials.
//! Diagnostics identify the setting and path without quoting file contents.

use std::fs::File;
use std::io::{self, Read};
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::Arc;

use pgwire::api::auth::sasl::scram::ScramServerAuth;
use pgwire::error::PgWireError;
use pgwire::tokio::tokio_rustls::rustls::crypto::ring;
use pgwire::tokio::tokio_rustls::rustls::pki_types::pem::{self, PemObject};
use pgwire::tokio::tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use pgwire::tokio::tokio_rustls::rustls::server::{NoServerSessionStorage, ParsedCertificate};
use pgwire::tokio::tokio_rustls::rustls::version::{TLS12, TLS13};
use pgwire::tokio::tokio_rustls::rustls::{self, ServerConfig};
use pgwire::tokio::TlsAcceptor;
use variables::{Key, Settings};

const MAX_PEM_FILE_BYTES: u64 = 1024 * 1024;
const POSTGRESQL_ALPN: &[u8] = b"postgresql";

pub(crate) struct ServerTls {
    acceptor: TlsAcceptor,
    required: bool,
    channel_binding_pem: Option<Arc<[u8]>>,
}

impl ServerTls {
    pub(crate) fn from_settings(settings: &Settings) -> io::Result<Option<Self>> {
        let enabled = settings.boolean(Key::Ssl);
        let required = settings.boolean(Key::SslRequired);
        if !enabled {
            if required {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ssl_required cannot be enabled when ssl is off",
                ));
            }
            return Ok(None);
        }

        let cert_path = non_empty_path(settings, Key::SslCertFile)?;
        let key_path = non_empty_path(settings, Key::SslKeyFile)?;

        let cert_pem = read_pem_file(Path::new(cert_path), Key::SslCertFile, false)?;
        let certs = parse_certificates(cert_path, &cert_pem)?;
        let key = load_private_key(key_path)?;

        // pgwire enables rustls with the ring crypto provider.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13, &TLS12])
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|error| map_rustls_config_error(cert_path, key_path, error))?;

        // Advertise PostgreSQL ALPN so libpq 17+ sslnegotiation=direct succeeds.
        config.alpn_protocols = vec![POSTGRESQL_ALPN.to_vec()];
        // Match PostgreSQL (SSL_OP_NO_TICKET): authenticate each session with a fresh handshake.
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});

        let channel_binding_pem = probe_channel_binding(&cert_pem);

        Ok(Some(Self {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            required,
            channel_binding_pem,
        }))
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        self.acceptor.clone()
    }

    pub(crate) fn required(&self) -> bool {
        self.required
    }

    pub(crate) fn channel_binding_pem(&self) -> Option<&[u8]> {
        self.channel_binding_pem.as_deref()
    }
}

struct ZeroizingBytes {
    bytes: Vec<u8>,
    sensitive: bool,
}

impl ZeroizingBytes {
    fn new(sensitive: bool) -> Self {
        Self {
            bytes: Vec::new(),
            sensitive,
        }
    }
}

impl Deref for ZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        if self.sensitive && !self.bytes.is_empty() {
            for byte in &mut self.bytes {
                // SAFETY: `byte` is a valid mutable reference into `self.bytes`.
                unsafe { std::ptr::write_volatile(byte, 0) };
            }
            compiler_fence(Ordering::SeqCst);
        }
    }
}

fn non_empty_path(settings: &Settings, key: Key) -> io::Result<&str> {
    let path = settings.text(key).trim();
    if path.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} must not be empty when ssl is on", key.name()),
        ));
    }
    Ok(path)
}

fn parse_certificates(path: &str, pem_bytes: &[u8]) -> io::Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_slice_iter(pem_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            rejected(
                Key::SslCertFile,
                path,
                io::ErrorKind::InvalidData,
                pem_error_reason(&error),
            )
        })?;
    if certs.is_empty() {
        return Err(rejected(
            Key::SslCertFile,
            path,
            io::ErrorKind::InvalidData,
            "no PEM certificate found",
        ));
    }
    // Validate every certificate in the chain (leaf and intermediates) as X.509
    // DER up front; rustls only checks the private key against the leaf entry.
    for (index, cert) in certs.iter().enumerate() {
        if let Err(error) = ParsedCertificate::try_from(cert) {
            let detail = match error {
                rustls::Error::InvalidCertificate(reason) => {
                    format!("invalid X.509 certificate #{} ({reason:?})", index + 1)
                }
                _ => format!("invalid X.509 certificate #{}", index + 1),
            };
            return Err(rejected(
                Key::SslCertFile,
                path,
                io::ErrorKind::InvalidData,
                detail,
            ));
        }
    }
    Ok(certs)
}

fn probe_channel_binding(cert_pem: &[u8]) -> Option<Arc<[u8]>> {
    // RFC 5929 `tls-server-end-point` hashes only the leaf certificate (#1).
    // Slice the first PEM block so intermediate signature algorithms do not
    // disable leaf channel binding.
    let leaf_pem = first_certificate_pem(cert_pem)?;
    let mut probe = ScramServerAuth::new();
    match probe.configure_certificate(leaf_pem) {
        Ok(()) => Some(Arc::<[u8]>::from(leaf_pem)),
        Err(PgWireError::UnsupportedCertificateSignatureAlgorithm | PgWireError::ApiError(_)) => {
            tracing::info!(
                "SCRAM-SHA-256-PLUS channel binding is not supported for the configured leaf certificate signature algorithm; advertising SCRAM-SHA-256 only"
            );
            None
        }
        Err(_) => None,
    }
}

fn first_certificate_pem(pem_bytes: &[u8]) -> Option<&[u8]> {
    const END_MARKER: &[u8] = b"-----END CERTIFICATE-----";
    let end_pos = pem_bytes
        .windows(END_MARKER.len())
        .position(|window| window == END_MARKER)?;
    let mut end = end_pos + END_MARKER.len();
    while end < pem_bytes.len() && matches!(pem_bytes[end], b'\r' | b'\n') {
        end += 1;
    }
    Some(&pem_bytes[..end])
}

fn load_private_key(path: &str) -> io::Result<PrivateKeyDer<'static>> {
    let pem_bytes = read_pem_file(Path::new(path), Key::SslKeyFile, true)?;
    let mut keys = PrivateKeyDer::pem_slice_iter(&pem_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            rejected(
                Key::SslKeyFile,
                path,
                io::ErrorKind::InvalidData,
                pem_error_reason(&error),
            )
        })?;
    if keys.is_empty() {
        let reason = if looks_like_encrypted_key(&pem_bytes) {
            "encrypted PEM private keys are not supported; provide an unencrypted PEM private key"
        } else {
            "no supported unencrypted PEM private key found"
        };
        return Err(rejected(
            Key::SslKeyFile,
            path,
            io::ErrorKind::InvalidData,
            reason,
        ));
    }
    if keys.len() > 1 {
        return Err(rejected(
            Key::SslKeyFile,
            path,
            io::ErrorKind::InvalidData,
            "file must contain a single PEM private key",
        ));
    }
    Ok(keys.remove(0))
}

fn looks_like_encrypted_key(bytes: &[u8]) -> bool {
    bytes
        .windows(b"ENCRYPTED".len())
        .any(|window| window == b"ENCRYPTED")
}

fn map_rustls_config_error(cert_path: &str, key_path: &str, error: rustls::Error) -> io::Error {
    match error {
        rustls::Error::InconsistentKeys(_) => rejected(
            Key::SslKeyFile,
            key_path,
            io::ErrorKind::InvalidInput,
            format!("private key does not match the server certificate in \"{cert_path}\""),
        ),
        rustls::Error::InvalidCertificate(reason) => rejected(
            Key::SslCertFile,
            cert_path,
            io::ErrorKind::InvalidData,
            format!("invalid server certificate ({reason:?})"),
        ),
        _ => rejected(
            Key::SslKeyFile,
            key_path,
            io::ErrorKind::InvalidData,
            "invalid or unsupported server private key",
        ),
    }
}

fn pem_error_reason(error: &pem::Error) -> &'static str {
    // Map PEM parse failures to static descriptions because rustls-pki-types
    // embeds raw lines from the file in IllegalSectionStart and MissingSectionEnd.
    match error {
        pem::Error::NoItemsFound => "no PEM section found",
        pem::Error::MissingSectionEnd { .. } => "missing PEM section end marker",
        pem::Error::IllegalSectionStart { .. } => "malformed PEM section header",
        pem::Error::Base64Decode(_) => "invalid base64 encoding in PEM section",
        pem::Error::SectionTooLarge => "PEM section exceeds maximum supported size",
        _ => "malformed PEM data",
    }
}

fn read_pem_file(path: &Path, key: Key, check_key_permissions: bool) -> io::Result<ZeroizingBytes> {
    let display = path.display().to_string();
    let file = open_nonblocking(path)
        .map_err(|error| rejected(key, &display, error.kind(), error))?;
    let metadata = file
        .metadata()
        .map_err(|error| rejected(key, &display, error.kind(), error))?;
    if !metadata.is_file() {
        return Err(rejected(
            key,
            &display,
            io::ErrorKind::InvalidInput,
            "path must refer to a regular file",
        ));
    }
    if check_key_permissions {
        validate_key_permissions(&display, &metadata)?;
    }
    if metadata.len() > MAX_PEM_FILE_BYTES {
        return Err(rejected(
            key,
            &display,
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {MAX_PEM_FILE_BYTES} bytes"),
        ));
    }
    let mut buffer = ZeroizingBytes::new(check_key_permissions);
    (&file)
        .take(MAX_PEM_FILE_BYTES + 1)
        .read_to_end(&mut buffer.bytes)
        .map_err(|error| rejected(key, &display, error.kind(), error))?;
    if buffer.len() as u64 > MAX_PEM_FILE_BYTES {
        return Err(rejected(
            key,
            &display,
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {MAX_PEM_FILE_BYTES} bytes"),
        ));
    }
    Ok(buffer)
}

#[cfg(unix)]
fn open_nonblocking(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    // Open with O_NONBLOCK so a FIFO or device node never blocks startup before fstat().
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    Ok(File::from(fd))
}

#[cfg(not(unix))]
fn open_nonblocking(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn validate_key_permissions(path: &str, metadata: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid() takes no arguments and always succeeds on POSIX platforms.
    let euid = unsafe { libc::geteuid() };
    let uid = metadata.uid();
    let mode = metadata.mode();

    // Match PostgreSQL's check_ssl_key_file_permissions() rule in be-secure-common.c:
    // the file must be owned by the effective server user (0600 or stricter)
    // or by root (0640 or stricter).
    if uid != euid && uid != 0 {
        return Err(rejected(
            Key::SslKeyFile,
            path,
            io::ErrorKind::PermissionDenied,
            "private key file must be owned by the database user or root",
        ));
    }
    let forbidden_bits = if uid == euid { 0o077 } else { 0o037 };
    if (mode & forbidden_bits) != 0 {
        return Err(rejected(
            Key::SslKeyFile,
            path,
            io::ErrorKind::PermissionDenied,
            "private key file has group or world access; permissions should be u=rw (0600) or less, or u=rw,g=r (0640) or less if owned by root",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_key_permissions(_path: &str, _metadata: &std::fs::Metadata) -> io::Result<()> {
    Ok(())
}

fn rejected(
    key: Key,
    path: &str,
    kind: io::ErrorKind,
    reason: impl std::fmt::Display,
) -> io::Error {
    io::Error::new(kind, format!("{} \"{path}\": {reason}", key.name()))
}
