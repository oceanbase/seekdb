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

//! Immutable local objects. Check every chunk before allowing any import,
//! and recheck each byte range while feeding the native reader.
use super::{invalid, sync};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};

const CHUNK: usize = 256 * 1024;
const MAX_CHUNKS: usize = 1 << 20;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    bytes: u64,
    chunks: Vec<String>,
}

fn damaged() -> io::Error {
    invalid("incomplete or damaged physical backup")
}
fn digest(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

pub(super) struct Writer {
    dir: PathBuf,
    file: File,
    manifest: Manifest,
    buffer: Vec<u8>,
}
impl Writer {
    pub fn create(path: &Path) -> io::Result<Self> {
        let dir = std::path::absolute(path)?;
        fs::create_dir(&dir)?;
        sync(dir.parent().ok_or_else(damaged)?)?;
        let file = File::create_new(dir.join("data"))?;
        Ok(Self {
            dir,
            file,
            manifest: Manifest {
                format: 1,
                bytes: 0,
                chunks: vec![],
            },
            buffer: Vec::with_capacity(CHUNK),
        })
    }
    fn chunk(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        if self.manifest.chunks.len() >= MAX_CHUNKS {
            return Err(invalid("backup exceeds 256 GiB"));
        }
        self.file.write_all(&self.buffer)?;
        self.manifest.chunks.push(digest(&self.buffer));
        self.manifest.bytes += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }
    pub fn publish(mut self) -> io::Result<()> {
        self.chunk()?;
        self.file.sync_all()?;
        sync(&self.dir)?;
        let mut file = File::create_new(self.dir.join("pending"))?;
        file.write_all(&serde_json::to_vec(&self.manifest)?)?;
        file.sync_all()?;
        fs::rename(self.dir.join("pending"), self.dir.join("manifest"))?;
        sync(&self.dir)
    }
}
impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(CHUNK - self.buffer.len());
        self.buffer.extend_from_slice(&bytes[..n]);
        if self.buffer.len() == CHUNK {
            self.chunk()?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) struct Reader {
    file: File,
    manifest: Manifest,
    index: usize,
    buf: Vec<u8>,
    pos: usize,
}

impl Reader {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let file = File::open(dir.join("manifest"))?;
        if file.metadata()?.len() > 72 << 20 {
            return Err(damaged());
        }
        let manifest: Manifest = serde_json::from_reader(io::BufReader::new(file))?;
        let file = File::open(dir.join("data"))?;
        if manifest.format != 1
            || manifest.bytes == 0
            || manifest.bytes != file.metadata()?.len()
            || manifest.chunks.len() > MAX_CHUNKS
            || manifest.bytes.div_ceil(CHUNK as u64) != manifest.chunks.len() as u64
        {
            return Err(damaged());
        }
        let mut reader = Self {
            file,
            manifest,
            index: 0,
            buf: Vec::with_capacity(CHUNK),
            pos: 0,
        };
        while reader.next_chunk()? {}
        reader.file.rewind()?;
        reader.index = 0;
        reader.buf.clear();
        Ok(reader)
    }
    fn next_chunk(&mut self) -> io::Result<bool> {
        let Some(expected) = self.manifest.chunks.get(self.index) else {
            return Ok(false);
        };
        if crate::shutdown::requested() {
            return Err(invalid("restore cancelled"));
        }
        let left = self.manifest.bytes - self.index as u64 * CHUNK as u64;
        self.buf.resize(left.min(CHUNK as u64) as usize, 0);
        self.file.read_exact(&mut self.buf)?;
        if digest(&self.buf) != *expected {
            return Err(damaged());
        }
        self.index += 1;
        self.pos = 0;
        Ok(true)
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.buf.len() && !self.next_chunk()? {
            return Ok(0);
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
