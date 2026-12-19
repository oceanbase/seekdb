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

//! The operator installs both the host and exact library/symbol pairs.
//! A SQL string cannot select a new executable or a different exported
//! function from an authorized library.
use sql::INativeTriggerHost;
use sql_error::{Diagnostic, SqlState};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

const MAX_FRAME: usize = 64 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(10);

struct TriggerHost {
    command: PathBuf,
    functions: Vec<(String, String, Option<String>)>,
}

pub(super) fn configured() -> Option<Arc<dyn INativeTriggerHost>> {
    static HOST: LazyLock<Option<Arc<dyn INativeTriggerHost>>> = LazyLock::new(|| {
        let command = PathBuf::from(std::env::var_os("SEEKDB_PG_TRIGGER_HOST")?);
        if !command.is_absolute() {
            return None;
        }
        let mut functions = Vec::new();
        for (key, scalar) in [
            ("SEEKDB_PG_TRIGGER_FUNCTIONS", false),
            ("SEEKDB_PG_SCALAR_FUNCTIONS", true),
        ] {
            let Some(list) = std::env::var_os(key) else {
                continue;
            };
            for entry in std::env::split_paths(&list) {
                let entry = entry.to_str()?;
                let (pair, signature) = if scalar {
                    let (pair, signature) = entry.rsplit_once('#')?;
                    (pair, Some(signature.to_owned()))
                } else {
                    (entry, None)
                };
                let (path, symbol) = pair.rsplit_once('#')?;
                if !Path::new(path).is_absolute() || symbol.is_empty() {
                    return None;
                }
                functions.push((path.to_owned(), symbol.to_owned(), signature));
            }
        }
        if functions.is_empty() {
            return None;
        }
        Some(Arc::new(TriggerHost { command, functions }))
    });
    HOST.clone()
}

struct Invocation(Child);

impl Drop for Invocation {
    fn drop(&mut self) {
        // Cancellation, client disconnect and a partial frame must also
        // reap the process. Child remembers a status obtained by try_wait.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn host_error() -> error::Error {
    Diagnostic::error(
        SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        "C trigger host failed",
    )
    .into()
}

fn size_limit() -> error::Error {
    Diagnostic::error(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        "C trigger message exceeds 64 MiB",
    )
    .into()
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

impl INativeTriggerHost for TriggerHost {
    fn call(
        &self,
        library: &str,
        symbol: &str,
        mut input: &[u8],
        check: &dyn Fn() -> error::Result<()>,
    ) -> error::Result<Vec<u8>> {
        let signature = if let Some(payload) = input.strip_prefix(b"PGF1") {
            let end = payload
                .iter()
                .position(|b| *b == 0)
                .ok_or_else(host_error)?;
            Some(std::str::from_utf8(&payload[..end]).map_err(|_| host_error())?)
        } else if input.starts_with(b"PGT1") {
            None
        } else {
            return Err(host_error());
        };
        let (path, name, _) = self
            .functions
            .iter()
            .find(|(path, name, sig)| {
                path == library && name == symbol && sig.as_deref() == signature
            })
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    if signature.is_some() {
                        "C scalar entry point is not permitted"
                    } else {
                        "C trigger entry point is not permitted"
                    },
                )
            })?;
        if input.len() > MAX_FRAME {
            return Err(size_limit());
        }
        check()?;
        // Half-close after sending a single request. Timeouts on both
        // directions let the SQL thread poll its normal cancellation probe.
        let (mut socket, peer) = UnixStream::pair()?;
        socket.set_read_timeout(Some(POLL))?;
        socket.set_write_timeout(Some(POLL))?;
        let mut child = Invocation(
            Command::new(&self.command)
                .env_clear()
                .current_dir("/")
                .arg(path)
                .arg(name)
                .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
                .stdout(Stdio::from(OwnedFd::from(peer)))
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| host_error())?,
        );
        while !input.is_empty() {
            check()?;
            match socket.write(input) {
                Ok(0) => return Err(host_error()),
                Ok(n) => input = &input[n..],
                Err(e) if retry(&e) => continue,
                Err(_) => return Err(host_error()),
            }
        }
        socket.shutdown(Shutdown::Write)?;
        let mut reply = Vec::new();
        let mut buf = [0; 8192];
        loop {
            check()?;
            match socket.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if reply.len() + n <= MAX_FRAME => reply.extend_from_slice(&buf[..n]),
                Ok(_) => return Err(size_limit()),
                Err(e) if retry(&e) => continue,
                Err(_) => return Err(host_error()),
            }
        }
        loop {
            check()?;
            if let Some(status) = child.0.try_wait()? {
                return if status.success() {
                    Ok(reply)
                } else {
                    Err(host_error())
                };
            }
            std::thread::park_timeout(Duration::from_millis(1));
        }
    }
}
