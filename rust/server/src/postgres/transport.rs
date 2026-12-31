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

use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use pgwire::tokio::server::{MaybeTls, PgWireMessageServerCodec};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::{Framed, FramedParts};

use super::Prepared;

pub(super) type Socket = Framed<Connection, PgWireMessageServerCodec<Prepared>>;

// 每个连接只有一个执行线程。协议层每次 poll 结束就释放锁，执行器写结果期间独占会话。
#[derive(Clone)]
pub(super) struct Connection {
    stream: Arc<Mutex<MaybeTls>>,
    socket: Arc<TcpStream>,
}

pub(super) fn attach(
    socket: Framed<MaybeTls, PgWireMessageServerCodec<Prepared>>,
    raw: Arc<TcpStream>,
) -> Socket {
    let parts = socket.into_parts();
    let connection = Connection {
        stream: Arc::new(Mutex::new(parts.io)),
        socket: raw,
    };
    let mut shared = FramedParts::new(connection, parts.codec);
    shared.read_buf = parts.read_buf;
    shared.write_buf = parts.write_buf;
    Framed::from_parts(shared)
}

impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream.lock().unwrap()).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.stream.lock().unwrap()).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream.lock().unwrap()).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.stream.lock().unwrap()).poll_shutdown(cx)
    }
}

impl Connection {
    pub(super) fn write_frame(&self, frame: &[u8]) -> io::Result<()> {
        let mut output = FrameWriter {
            socket: &self.socket,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        self.write_to(&mut output, frame).inspect_err(|_| {
            // 部分帧发出后不能再跟随错误消息。
            let _ = self.socket.shutdown(Shutdown::Both);
        })
    }

    fn write_to(&self, output: &mut FrameWriter<'_>, frame: &[u8]) -> io::Result<()> {
        match &mut *self.stream.lock().unwrap() {
            MaybeTls::Plain(_) => output.write_all(frame),
            MaybeTls::Tls(stream) => {
                let session = stream.get_mut().1;
                // 逐块排空密文，超长行也只占用有界的额外缓冲。
                for chunk in frame.chunks(16 * 1024) {
                    session.writer().write_all(chunk)?;
                    while session.wants_write() {
                        if session.write_tls(output)? == 0 {
                            return Err(io::ErrorKind::WriteZero.into());
                        }
                    }
                }
                Ok(())
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}

struct FrameWriter<'a> {
    socket: &'a TcpStream,
    deadline: Instant,
}

impl Write for FrameWriter<'_> {
    fn write(&mut self, frame: &[u8]) -> io::Result<usize> {
        loop {
            if crate::shutdown::requested() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            match self.socket.write(frame) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = self.deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let millis = remaining.as_millis().clamp(1, 100) as i32;
                    crate::socket_wait::writable(self.socket, millis)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
