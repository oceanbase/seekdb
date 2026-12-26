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

//! Only the envelope is shared between local objects and peer transfers.
use super::{
    control::{Cut, History},
    db_error, invalid,
};
use extension_api::{Provider, Remote, CHUNK};
use serde::{Deserialize, Serialize};
use sql::RowStore;
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u32,
    history: History,
    from: Option<[u64; 5]>,
}

struct Limited<W> {
    inner: W,
    deadline: Instant,
    remaining: u64,
}
impl<W: Write> Write for Limited<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if crate::shutdown::requested()
            || Instant::now() > self.deadline
            || self.remaining < buf.len() as u64
        {
            return Err(invalid("physical transfer cancelled or expired"));
        }
        let n = self.inner.write(buf)?;
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn send(
    store: &RowStore,
    history: History,
    from: Option<Cut>,
    stream: &mut dyn Write,
) -> io::Result<Cut> {
    if from.is_some_and(|c| c.history != history) {
        return Err(invalid("wrong dataset or history"));
    }
    let from = from.map(|c| c.position);
    let bytes = serde_json::to_vec(&Envelope {
        version: 1,
        history,
        from,
    })?;
    let mut output = BufWriter::with_capacity(
        CHUNK,
        Limited {
            inner: stream,
            deadline: Instant::now() + Duration::from_secs(600),
            remaining: 256 << 30,
        },
    );
    output.write_all(&(bytes.len() as u32).to_be_bytes())?;
    output.write_all(&bytes)?;
    let position = store.export_physical(from, &mut output).map_err(db_error)?;
    output.flush()?;
    Ok(Cut { history, position })
}

pub(super) fn receive(
    input: &mut dyn Read,
    expected: Option<Cut>,
    install: impl FnOnce(&mut dyn Read) -> io::Result<[u64; 5]>,
) -> io::Result<Cut> {
    let mut stream = BufReader::with_capacity(CHUNK, input);
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 4096 {
        return Err(invalid("invalid backup header"));
    }
    let mut b = vec![0; n];
    stream.read_exact(&mut b)?;
    let envelope: Envelope = serde_json::from_slice(&b)?;
    if envelope.version != 1
        || envelope.from.map(|position| Cut {
            history: envelope.history,
            position,
        }) != expected
    {
        return Err(invalid("missing range or divergent history"));
    }
    Ok(Cut {
        history: envelope.history,
        position: install(&mut stream)?,
    })
}

pub(super) fn object(
    provider: Provider,
    path: &Path,
    op: u32,
    run: impl FnOnce(&mut Remote<'_>) -> io::Result<Cut>,
) -> io::Result<Cut> {
    let full = std::path::absolute(path)?;
    let name = full
        .to_str()
        .ok_or_else(|| invalid("expected UTF-8 backup path"))?;
    let mut result = None;
    let mut task = Some(run);
    provider.call(
        op,
        name.as_bytes(),
        |code, _, _, stream: &mut Remote<'_>| {
            if code != op {
                return Err(invalid("invalid object capability"));
            }
            result = Some(task
                .take()
                .ok_or_else(|| invalid("closed object capability"))?(
                stream
            )?);
            Ok(0)
        },
    )?;
    result.ok_or_else(|| invalid("provider did not transfer the object"))
}
