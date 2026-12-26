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

//! One mutually authenticated gRPC endpoint per enabled service. Only the
//! caller thread touches the package callback. Tokio tasks own bounded frames.
use extension_api::{CHUNK, READ, RPC, Remote, WRITE, package};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, io, net::SocketAddr, path::PathBuf, sync::mpsc, time::Duration};
use tokio::{
    runtime::{Builder, Runtime},
    sync::mpsc as queue,
    time::timeout,
};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{
    Request, Response, Status,
    transport::{Certificate, ClientTlsConfig, Endpoint, Identity, Server, ServerTlsConfig},
};

#[derive(Clone, PartialEq, prost::Message)]
pub struct Frame {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}
include!(concat!(env!("OUT_DIR"), "/physical.v1.Transfer.rs"));
use transfer_client::TransferClient;
use transfer_server::{Transfer, TransferServer};

const WAIT: Duration = Duration::from_secs(10);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    address: SocketAddr,
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    peer_sha256: Option<String>,
    server_name: Option<String>,
}
fn err(e: impl ToString) -> io::Error {
    io::Error::other(e.to_string())
}
type Output = queue::Sender<Result<Frame, Status>>;
struct Service {
    pending: mpsc::SyncSender<(Vec<u8>, Output)>,
    peer: String,
}

#[tonic::async_trait]
impl Transfer for Service {
    type FetchStream = ReceiverStream<Result<Frame, Status>>;
    async fn fetch(&self, request: Request<Frame>) -> Result<Response<Self::FetchStream>, Status> {
        let certs = request
            .peer_certs()
            .ok_or_else(|| Status::unauthenticated("no peer identity"))?;
        let cert = certs
            .first()
            .ok_or_else(|| Status::unauthenticated("missing leaf"))?;
        if format!("{:x}", Sha256::digest(cert.as_ref())) != self.peer {
            return Err(Status::permission_denied("untrusted replication peer"));
        }
        let (tx, rx) = queue::channel(4);
        self.pending
            .try_send((request.into_inner().data, tx))
            .map_err(|_| Status::resource_exhausted("transfer busy"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

fn serve(
    rt: &Runtime,
    config: Config,
    identity: Identity,
    ca: Certificate,
    peer: &mut Remote<'_>,
) -> io::Result<u64> {
    let pin = config
        .peer_sha256
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| err("expected client leaf SHA256"))?;
    let tls = ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(ca)
        .timeout(WAIT);
    let mut service = Server::builder()
        .tls_config(tls)
        .map_err(|e| err(format!("configure server TLS {e:?}")))?
        .max_concurrent_streams(4)
        .concurrency_limit_per_connection(2);
    let listener = rt.block_on(tokio::net::TcpListener::bind(config.address))?;
    let (tx, rx) = mpsc::sync_channel(2);
    let adapter = TransferServer::new(Service {
        pending: tx,
        peer: pin,
    })
    .max_decoding_message_size(8192)
    .max_encoding_message_size(CHUNK + 16);
    let server = rt.spawn(async move {
        service
            .add_service(adapter)
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });
    peer.call(1, &[], extension_api::reject)?;
    while peer.call(3, &[], extension_api::reject)? == 0 {
        let (request, stream) = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) if !server.is_finished() => continue,
            Err(_) => return Err(err("RPC server stopped")),
        };
        let result = peer.call(2, &request, |op, b: &[u8], _, _| {
            if op != WRITE {
                return Err(err("source channel is write-only"));
            }
            rt.block_on(timeout_send(&stream, Ok(Frame { data: b.to_vec() })))?;
            Ok(b.len() as u64)
        });
        if let Err(error) = result {
            let _ = rt.block_on(timeout_send(
                &stream,
                Err(Status::failed_precondition(error.to_string())),
            ));
        }
    }
    server.abort();
    let _ = rt.block_on(server);
    Ok(0)
}
async fn timeout_send(stream: &Output, value: Result<Frame, Status>) -> io::Result<()> {
    timeout(WAIT, stream.send(value))
        .await
        .map_err(err)?
        .map_err(err)
}

fn endpoint(config: Config, identity: Identity, ca: Certificate) -> io::Result<Endpoint> {
    let tls = ClientTlsConfig::new()
        .identity(identity)
        .ca_certificate(ca)
        .domain_name(
            config
                .server_name
                .ok_or_else(|| err("missing peer DNS name"))?,
        );
    let channel = Endpoint::from_shared(format!("https://{}", config.address))
        .map_err(err)?
        .tls_config(tls)
        .map_err(|e| err(format!("configure client TLS {e:?}")))?
        .connect_timeout(WAIT)
        .timeout(WAIT);
    Ok(channel)
}
fn fetch(
    rt: &Runtime,
    config: Config,
    identity: Identity,
    ca: Certificate,
    peer: &mut Remote<'_>,
) -> io::Result<u64> {
    let channel = endpoint(config, identity, ca)?;
    let channel = rt
        .block_on(channel.connect())
        .map_err(|e| err(format!("connect to source {e:?}")))?;
    let mut client = TransferClient::new(channel)
        .max_decoding_message_size(CHUNK + 16)
        .max_encoding_message_size(8192);
    loop {
        let mut request = vec![];
        let more = peer.call(4, &[], |op, b: &[u8], _, _| {
            if op != WRITE || b.len() + request.len() > 8000 {
                return Err(err("invalid request frame"));
            }
            request.extend_from_slice(b);
            Ok(b.len() as u64)
        })?;
        if request.is_empty() {
            return Ok(0);
        }
        let mut stream = rt
            .block_on(client.fetch(Frame { data: request }))
            .map_err(err)?
            .into_inner();
        let mut buf = vec![];
        let mut pos = 0;
        let mut eof = false;
        peer.call(5, &[], |op, _, out: &mut [u8], _| {
            if op != READ {
                return Err(err("destination channel is read-only"));
            }
            if pos == buf.len() && !eof {
                match rt
                    .block_on(async { timeout(WAIT, stream.message()).await })
                    .map_err(err)?
                    .map_err(err)?
                {
                    Some(frame) if !frame.data.is_empty() && frame.data.len() <= CHUNK => {
                        buf = frame.data;
                        pos = 0;
                    }
                    None => eof = true,
                    _ => return Err(err("invalid response frame")),
                }
            }
            let n = out.len().min(buf.len() - pos);
            out[..n].copy_from_slice(&buf[pos..pos + n]);
            pos += n;
            Ok(n as u64)
        })?;
        if !eof {
            return Err(err("unfinished response"));
        }
        if more == 0 {
            return Ok(0);
        }
    }
}

fn run(op: u32, bytes: &[u8], _: &mut [u8], peer: &mut Remote<'_>) -> io::Result<u64> {
    let cfg: Config = serde_json::from_slice(bytes)?;
    let ca = Certificate::from_pem(fs::read(&cfg.ca)?);
    let identity = Identity::from_pem(fs::read(&cfg.cert)?, fs::read(&cfg.key)?);
    if op == 3 {
        endpoint(cfg, identity, ca)?;
        return Ok(0);
    }
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()?;
    match op {
        1 => serve(&rt, cfg, identity, ca, peer),
        2 => fetch(&rt, cfg, identity, ca, peer),
        _ => Err(err("unsupported RPC capability")),
    }
}
package!(RPC, run);
