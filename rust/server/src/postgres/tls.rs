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

use std::{env, io, sync::Arc};

use futures_util::SinkExt;
use pgwire::api::ClientInfo;
use pgwire::error::ErrorInfo;
use pgwire::messages::PgWireBackendMessage;
use pgwire::tokio::server::{negotiate_tls, MaybeTls, PgWireMessageServerCodec};
use pgwire::tokio::tokio_rustls::rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use pgwire::tokio::TlsAcceptor;
use tokio::net::TcpStream;
use tokio_util::codec::Framed;

use super::Prepared;

pub(crate) enum Tls {
    Off,
    Allow(TlsAcceptor),
    Require(TlsAcceptor),
}

impl Tls {
    pub(crate) fn from_env() -> io::Result<Self> {
        let mode = env::var_os("SEEKDB_PG_TLS").unwrap_or_else(|| "off".into());
        let cert = env::var_os("SEEKDB_PG_TLS_CERT");
        let key = env::var_os("SEEKDB_PG_TLS_KEY");
        let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
        let required = match mode.to_str() {
            Some("off") if cert.is_none() && key.is_none() => return Ok(Self::Off),
            Some("allow") => false,
            Some("require") => true,
            _ => {
                return Err(invalid(
                    "invalid SEEKDB_PG_TLS mode or certificate paths with TLS off",
                ))
            }
        };
        let (Some(cert), Some(key)) = (cert, key) else {
            return Err(invalid(
                "TLS requires SEEKDB_PG_TLS_CERT and SEEKDB_PG_TLS_KEY",
            ));
        };
        let certificates = CertificateDer::pem_file_iter(cert)
            .map_err(|_| invalid("cannot open SEEKDB_PG_TLS_CERT"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("invalid certificate chain in SEEKDB_PG_TLS_CERT"))?;
        let private_key = PrivateKeyDer::from_pem_file(key)
            .map_err(|_| invalid("invalid or unreadable SEEKDB_PG_TLS_KEY"))?;
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certificates, private_key)
            .map_err(|_| invalid("invalid PostgreSQL TLS certificate or mismatched key"))?;
        config.alpn_protocols = vec![b"postgresql".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        Ok(if required {
            Self::Require(acceptor)
        } else {
            Self::Allow(acceptor)
        })
    }

    pub(super) async fn negotiate(
        &self,
        stream: TcpStream,
    ) -> io::Result<Option<Framed<MaybeTls, PgWireMessageServerCodec<Prepared>>>> {
        let acceptor = match self {
            Self::Off => None,
            Self::Allow(tls) | Self::Require(tls) => Some(tls.clone()),
        };
        let Some(mut socket) = negotiate_tls(stream, acceptor).await? else {
            return Ok(None);
        };
        // 在密码验证和本机免密入口之前统一检查，握手错误不能回退到明文。
        if matches!(self, Self::Require(_)) && !socket.is_secure() {
            let error = ErrorInfo::new("FATAL".into(), "28000".into(), "TLS is required".into());
            socket
                .send(PgWireBackendMessage::ErrorResponse(error.into()))
                .await?;
            return Ok(None);
        }
        Ok(Some(socket))
    }
}
