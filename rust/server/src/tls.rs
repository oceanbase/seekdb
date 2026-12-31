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

//! Server identity for encrypted client connections, read once at startup.
//! Errors name the setting and the file but never quote file contents.
use std::fmt::Display;
use std::fs::File;
use std::io::{self, Read};
use std::sync::Arc;

use pgwire::tokio::tokio_rustls::rustls::{
    self,
    crypto::ring,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::NoServerSessionStorage,
    version::{TLS12, TLS13},
    ServerConfig,
};
use pgwire::tokio::TlsAcceptor;
use variables::{Key, Settings};

pub(crate) struct Tls {
    pub(crate) acceptor: TlsAcceptor,
    /// Refuse clients that log in without encryption.
    pub(crate) required: bool,
}

impl Tls {
    pub(crate) fn load(settings: &Settings) -> io::Result<Option<Self>> {
        let required = settings.boolean(Key::SslRequired);
        if !settings.boolean(Key::Ssl) {
            if required {
                return Err(invalid("ssl_required is on but ssl is off"));
            }
            return Ok(None);
        }
        // pgwire already builds rustls with ring. It is deprecated only because it
        // lacks post-quantum key exchange.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13, &TLS12])
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(certificates(settings)?, private_key(settings)?)
            .map_err(|error| match error {
                rustls::Error::InconsistentKeys(_) => rejected(
                    settings,
                    Key::SslKeyFile,
                    "private key does not match the certificate in ssl_cert_file",
                ),
                rustls::Error::InvalidCertificate(reason) => rejected(
                    settings,
                    Key::SslCertFile,
                    format!("invalid server certificate: {reason:?}"),
                ),
                _ => rejected(
                    settings,
                    Key::SslKeyFile,
                    "invalid or unsupported private key",
                ),
            })?;
        // Clients that skip SSLRequest must agree on this protocol name.
        config.alpn_protocols = vec![b"postgresql".to_vec()];
        // Like PostgreSQL, authenticate every connection with a full handshake.
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Ok(Some(Self {
            acceptor: Arc::new(config).into(),
            required,
        }))
    }
}

fn certificates(settings: &Settings) -> io::Result<Vec<CertificateDer<'static>>> {
    let key = Key::SslCertFile;
    let (_, pem) = read(settings, key)?;
    let chain = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| rejected(settings, key, "malformed PEM data"))?;
    if chain.is_empty() {
        return Err(rejected(settings, key, "no PEM certificate found"));
    }
    Ok(chain)
}

fn private_key(settings: &Settings) -> io::Result<PrivateKeyDer<'static>> {
    use rustls::pki_types::pem::Error;
    let key = Key::SslKeyFile;
    let (file, pem) = read(settings, key)?;
    if exposed(&file)? {
        return Err(rejected(
            settings,
            key,
            "private key has group or world access, \
            permissions should be 0600, or 0640 if root owns the file",
        ));
    }
    // The parser's own message can include text from the file.
    PrivateKeyDer::from_pem_slice(&pem).map_err(|error| {
        rejected(
            settings,
            key,
            match error {
                Error::NoItemsFound => "no unencrypted PEM private key found",
                _ => "malformed PEM data",
            },
        )
    })
}

/// Apply the same ownership rules as PostgreSQL.
#[cfg(unix)]
fn exposed(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no arguments and always succeeds.
    let root_owned = metadata.uid() == 0 && unsafe { libc::geteuid() } != 0;
    Ok(metadata.mode() & if root_owned { 0o027 } else { 0o077 } != 0)
}

#[cfg(windows)]
fn exposed(_: &File) -> io::Result<bool> {
    Ok(false)
}

fn read(settings: &Settings, key: Key) -> io::Result<(File, Vec<u8>)> {
    let mut contents = Vec::new();
    let file = File::open(settings.text(key))
        .and_then(|mut file| file.read_to_end(&mut contents).map(|_| file))
        .map_err(|error| rejected(settings, key, error))?;
    Ok((file, contents))
}

fn rejected(settings: &Settings, key: Key, reason: impl Display) -> io::Error {
    invalid(format!("{} {:?}: {reason}", key.name(), settings.text(key)))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
