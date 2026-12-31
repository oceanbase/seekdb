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

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use pgwire::tokio::tokio_rustls::rustls;
use pgwire::tokio::tokio_rustls::rustls::pki_types::pem::{self, PemObject};
use pgwire::tokio::tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use pgwire::tokio::TlsAcceptor;
use variables::{Key, Settings};

const MAX_PEM_FILE_BYTES: u64 = 1024 * 1024;
const POSTGRESQL_ALPN: &[u8] = b"postgresql";

pub(crate) struct TlsConfig {
    acceptor: TlsAcceptor,
    required: bool,
}

impl TlsConfig {
    pub(crate) fn from_settings(settings: &Settings) -> io::Result<Option<Self>> {
        let cert_path = settings.text(Key::SslCertFile).trim();
        let key_path = settings.text(Key::SslKeyFile).trim();
        let required = settings.boolean(Key::SslRequire);

        match (cert_path.is_empty(), key_path.is_empty()) {
            (true, true) => {
                if required {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "ssl_require requires both ssl_cert_file and ssl_key_file to be configured",
                    ));
                }
                return Ok(None);
            }
            (false, true) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ssl_cert_file is configured without ssl_key_file",
                ));
            }
            (true, false) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ssl_key_file is configured without ssl_cert_file",
                ));
            }
            (false, false) => {}
        }

        let cert_bytes = read_pem_file(Path::new(cert_path), "certificate", false)?;
        let certs = CertificateDer::pem_slice_iter(&cert_bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid TLS certificate file \"{cert_path}\": {}",
                        pem_error_reason(&error)
                    ),
                )
            })?;
        if certs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("TLS certificate file \"{cert_path}\" contains no certificates"),
            ));
        }

        let mut key_bytes = read_pem_file(Path::new(key_path), "private key", true)?;
        let keys_result = PrivateKeyDer::pem_slice_iter(&key_bytes).collect::<Result<Vec<_>, _>>();
        key_bytes.fill(0);
        let mut keys = keys_result.map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid TLS private key file \"{key_path}\": {}",
                    pem_error_reason(&error)
                ),
            )
        })?;
        if keys.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "TLS private key file \"{key_path}\" contains no supported unencrypted private key"
                ),
            ));
        }
        if keys.len() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "TLS private key file \"{key_path}\" must contain a single private key"
                ),
            ));
        }
        let key = keys.remove(0);

        let mut server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "load TLS certificate \"{cert_path}\" and private key \"{key_path}\": {error}"
                    ),
                )
            })?;
        server_config.alpn_protocols = vec![POSTGRESQL_ALPN.to_vec()];

        Ok(Some(Self {
            acceptor: TlsAcceptor::from(Arc::new(server_config)),
            required,
        }))
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        self.acceptor.clone()
    }

    pub(crate) fn required(&self) -> bool {
        self.required
    }
}

fn read_pem_file(path: &Path, kind: &str, check_key_permissions: bool) -> io::Result<Vec<u8>> {
    let file = open_nonblocking(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("open TLS {kind} file \"{}\": {error}", path.display()),
        )
    })?;
    let metadata = file.metadata().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("inspect TLS {kind} file \"{}\": {error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("TLS {kind} file \"{}\" must be a regular file", path.display()),
        ));
    }
    if check_key_permissions {
        validate_key_permissions(path, &metadata)?;
    }

    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_PEM_FILE_BYTES + 1).read_to_end(&mut bytes) {
        if check_key_permissions {
            bytes.fill(0);
        }
        return Err(io::Error::new(
            error.kind(),
            format!("read TLS {kind} file \"{}\": {error}", path.display()),
        ));
    }
    if bytes.len() as u64 > MAX_PEM_FILE_BYTES {
        bytes.fill(0);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "TLS {kind} file \"{}\" exceeds maximum size of {MAX_PEM_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

fn pem_error_reason(error: &pem::Error) -> &'static str {
    // Map PEM errors to static strings so raw file bytes carried by
    // rustls-pki-types (IllegalSectionStart/MissingSectionEnd) never enter logs.
    match error {
        pem::Error::MissingSectionEnd { .. } => "missing PEM section end marker",
        pem::Error::IllegalSectionStart { .. } => "malformed PEM section header",
        pem::Error::Base64Decode(_) => "invalid PEM base64 encoding",
        pem::Error::SectionTooLarge => "PEM section exceeds maximum size",
        _ => "malformed PEM encoding",
    }
}

fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    // Open with O_NONBLOCK so a FIFO/named pipe or blocking device never hangs
    // before fstat() validates that the descriptor refers to a regular file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(unix)]
fn validate_key_permissions(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid() has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let uid = metadata.uid();
    let mode = metadata.mode();

    // Match PostgreSQL's be-secure-common.c key ownership and mode checks.
    if uid != euid && uid != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "TLS private key file \"{}\" must be owned by the server user or root",
                path.display()
            ),
        ));
    }
    if uid == euid {
        if (mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "TLS private key file \"{}\" has group or world access; permissions must be u=rw (0600) or less",
                    path.display()
                ),
            ));
        }
    } else if (mode & 0o037) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "TLS private key file \"{}\" has excessive group or world access; root-owned key permissions must be u=rw,g=r (0640) or less",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_key_permissions(_path: &Path, _metadata: &std::fs::Metadata) -> io::Result<()> {
    Ok(())
}
