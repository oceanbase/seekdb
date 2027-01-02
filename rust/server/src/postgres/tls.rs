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
use std::io;
use std::sync::Arc;

use pgwire::tokio::tokio_rustls::rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use pgwire::tokio::TlsAcceptor;
use variables::{Key, Settings};

pub(crate) struct TlsConfig {
    pub(super) acceptor: Option<TlsAcceptor>,
    pub(super) required: bool,
}

impl TlsConfig {
    pub(crate) fn load(settings: &Settings) -> io::Result<Self> {
        let required = settings.boolean(Key::SslRequired);
        if !settings.boolean(Key::Ssl) {
            if required {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ssl_required needs ssl=on",
                ));
            }
            return Ok(Self {
                acceptor: None,
                required,
            });
        }

        // Do not include parser diagnostics or key material in startup logs.
        let certs = CertificateDer::pem_reader_iter(open(settings, Key::SslCertFile)?)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::other("invalid ssl_cert_file"))?;
        if certs.is_empty() {
            return Err(io::Error::other("no certificates in ssl_cert_file"));
        }
        let private = open(settings, Key::SslKeyFile)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = private.metadata()?;
            let owner = metadata.uid();
            let mask = if owner == 0 { 0o037 } else { 0o077 };
            if owner != 0 && owner != rustix::process::geteuid().as_raw() {
                return Err(io::Error::other(
                    "ssl_key_file must be owned by the server user or root",
                ));
            }
            if metadata.mode() & mask != 0 {
                return Err(io::Error::other(
                    "ssl_key_file permissions are too open (use 0600)",
                ));
            }
        }
        let key = PrivateKeyDer::from_pem_reader(private)
            .map_err(|_| io::Error::other("invalid ssl_key_file"))?;
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|_| io::Error::other("invalid or mismatched TLS certificate and key"))?;
        config.alpn_protocols = vec![b"postgresql".to_vec()];
        Ok(Self {
            acceptor: Some(TlsAcceptor::from(Arc::new(config))),
            required,
        })
    }
}

fn open(settings: &Settings, key: Key) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Check the open descriptor without hanging on an accidental FIFO.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(settings.text(key))
        .map_err(|e| io::Error::new(e.kind(), format!("cannot open {}: {e}", key.name())))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} must be a regular file",
            key.name()
        )));
    }
    Ok(file)
}
