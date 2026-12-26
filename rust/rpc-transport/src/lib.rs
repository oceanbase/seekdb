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

//! Authenticated server streams. A request owns its response channel.
//! Only the caller thread drives storage, outside the transport runtime.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    net::SocketAddr,
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};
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

mod wire {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Frame {
        #[prost(bytes = "vec", tag = "1")]
        pub data: Vec<u8>,
    }
    include!(concat!(env!("OUT_DIR"), "/physical.v1.Transfer.rs"));
}
use wire::{
    Frame,
    transfer_client::TransferClient,
    transfer_server::{Transfer, TransferServer},
};

const CHUNK: usize = 256 * 1024;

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

fn credentials(bytes: &[u8]) -> io::Result<(Config, Identity, Certificate)> {
    let cfg: Config = serde_json::from_slice(bytes)?;
    let ca = Certificate::from_pem(fs::read(&cfg.ca)?);
    let identity = Identity::from_pem(fs::read(&cfg.cert)?, fs::read(&cfg.key)?);
    Ok((cfg, identity, ca))
}

fn runtime() -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
}

pub struct Reply {
    handle: tokio::runtime::Handle,
    stream: Output,
}
impl Write for Reply {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let size = bytes.len().min(CHUNK);
        let frame = Frame {
            data: bytes[..size].to_vec(),
        };
        self.handle
            .block_on(timeout_send(&self.stream, Ok(frame)))?;
        Ok(size)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn serve(
    config: &[u8],
    ready: impl FnOnce(),
    cancelled: impl Fn() -> bool,
    mut respond: impl FnMut(&[u8], Reply) -> io::Result<()>,
) -> io::Result<()> {
    let (config, identity, ca) = credentials(config)?;
    let rt = runtime()?;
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
    ready();
    while !cancelled() {
        let (request, stream) = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) if !server.is_finished() => continue,
            Err(_) => return Err(err("RPC server stopped")),
        };
        let reply = Reply {
            handle: rt.handle().clone(),
            stream: stream.clone(),
        };
        let result = respond(&request, reply);
        if let Err(error) = result {
            let _ = rt.block_on(timeout_send(
                &stream,
                Err(Status::failed_precondition(error.to_string())),
            ));
        }
    }
    server.abort();
    let _ = rt.block_on(server);
    Ok(())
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

/// The caller drops the client on a transport error. No task outlives it.
pub struct Client {
    endpoint: Endpoint,
    connection: Option<TransferClient<tonic::transport::Channel>>,
    rt: Runtime,
}

impl Client {
    pub fn open(bytes: &[u8]) -> io::Result<Self> {
        let (config, identity, ca) = credentials(bytes)?;
        Ok(Self {
            endpoint: endpoint(config, identity, ca)?,
            connection: None,
            rt: runtime()?,
        })
    }

    pub fn fetch(&mut self, request: Vec<u8>) -> io::Result<Input> {
        if request.is_empty() || request.len() > 8000 {
            return Err(err("invalid request frame"));
        }
        if self.connection.is_none() {
            let channel = self
                .rt
                .block_on(self.endpoint.connect())
                .map_err(|e| err(format!("connect to source {e:?}")))?;
            self.connection = Some(
                TransferClient::new(channel)
                    .max_decoding_message_size(CHUNK + 16)
                    .max_encoding_message_size(8192),
            );
        }
        let client = self.connection.as_mut().unwrap();
        let stream = self
            .rt
            .block_on(client.fetch(Frame { data: request }))
            .map_err(err)?
            .into_inner();
        Ok(Input {
            handle: self.rt.handle().clone(),
            stream,
            buf: vec![],
            pos: 0,
            eof: false,
        })
    }
}

pub struct Input {
    handle: tokio::runtime::Handle,
    stream: tonic::Streaming<Frame>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}
impl Read for Input {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.buf.len() && !self.eof {
            match self
                .handle
                .block_on(async { timeout(WAIT, self.stream.message()).await })
                .map_err(err)?
                .map_err(err)?
            {
                Some(frame) if !frame.data.is_empty() && frame.data.len() <= CHUNK => {
                    self.buf = frame.data;
                    self.pos = 0;
                }
                None => self.eof = true,
                _ => return Err(err("invalid response frame")),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
