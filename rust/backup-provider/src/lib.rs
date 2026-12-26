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

//! A destination is an immutable directory. Publish its manifest last.
//! Data and manifest are synced before the parent directory is synced.
use extension_api::{BACKUP, CHUNK, READ, Remote, WRITE, package};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    bytes: u64,
    chunks: Vec<String>,
}

fn invalid() -> io::Error {
    io::Error::other("incomplete or damaged physical backup")
}
fn sync(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}
fn digest(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

fn store(dir: &Path, peer: &mut Remote<'_>) -> io::Result<u64> {
    fs::create_dir(dir)?;
    let parent = dir.parent().ok_or_else(invalid)?;
    sync(parent)?;
    let mut data = File::create_new(dir.join("data"))?;
    let mut manifest = Manifest {
        format: 1,
        bytes: 0,
        chunks: vec![],
    };
    let mut buffer = Vec::with_capacity(CHUNK);
    let mut flush = |buffer: &mut Vec<u8>| -> io::Result<()> {
        if !buffer.is_empty() {
            if manifest.chunks.len() >= 1 << 20 {
                return Err(io::Error::other("backup exceeds 256 GiB"));
            }
            data.write_all(buffer)?;
            manifest.chunks.push(digest(buffer));
            manifest.bytes += buffer.len() as u64;
            buffer.clear();
        }
        Ok(())
    };
    let result = peer.call(1, &[], |op, b: &[u8], _, _| {
        if op != WRITE {
            return Err(invalid());
        }
        let n = b.len().min(CHUNK - buffer.len());
        buffer.extend_from_slice(&b[..n]);
        if buffer.len() == CHUNK {
            flush(&mut buffer)?
        }
        Ok(n as u64)
    })?;
    flush(&mut buffer)?;
    data.sync_all()?;
    sync(dir)?;
    let mut file = File::create_new(dir.join("pending"))?;
    file.write_all(&serde_json::to_vec(&manifest)?)?;
    file.sync_all()?;
    fs::rename(dir.join("pending"), dir.join("manifest"))?;
    sync(dir)?;
    Ok(result)
}

fn load(dir: &Path, peer: &mut Remote<'_>) -> io::Result<u64> {
    let file = File::open(dir.join("manifest"))?;
    if file.metadata()?.len() > 72 << 20 {
        return Err(invalid());
    }
    let manifest: Manifest = serde_json::from_reader(io::BufReader::new(file))?;
    let mut data = File::open(dir.join("data"))?;
    if manifest.format != 1
        || manifest.bytes == 0
        || data.metadata()?.len() != manifest.bytes
        || manifest.chunks.len() as u64 != manifest.bytes.div_ceil(CHUNK as u64)
    {
        return Err(invalid());
    }
    // Verify the complete chain before allowing a mutating callback. Recheck
    // each borrowed chunk during consumption to detect changes after the scan.
    use std::io::Seek;
    let mut buffer = vec![0; CHUNK];
    let mut left = manifest.bytes;
    for expected in &manifest.chunks {
        let n = left.min(CHUNK as u64) as usize;
        data.read_exact(&mut buffer[..n])?;
        if digest(&buffer[..n]) != *expected {
            return Err(invalid());
        }
        left -= n as u64;
    }
    data.rewind()?;
    let mut chunks = manifest.chunks.into_iter();
    let mut range = 0..0;
    let mut remaining = manifest.bytes;
    let mut next = |buffer: &mut [u8]| -> io::Result<usize> {
        let n = remaining.min(CHUNK as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        data.read_exact(&mut buffer[..n])?;
        if chunks.next().ok_or_else(invalid)? != digest(&buffer[..n]) {
            return Err(invalid());
        }
        remaining -= n as u64;
        Ok(n)
    };
    let result = peer.call(2, &[], |op, _, out: &mut [u8], _| {
        if op != READ {
            return Err(invalid());
        }
        if range.is_empty() {
            range = 0..next(&mut buffer)?
        }
        let n = out.len().min(range.len());
        out[..n].copy_from_slice(&buffer[range.start..range.start + n]);
        range.start += n;
        Ok(n as u64)
    })?;
    // Even a bounded restore must prove the advertised archive coverage.
    while next(&mut buffer)? != 0 {}
    Ok(result)
}
fn run(op: u32, b: &[u8], _: &mut [u8], peer: &mut Remote<'_>) -> io::Result<u64> {
    let path = Path::new(std::str::from_utf8(b).map_err(io::Error::other)?);
    if !path.is_absolute() {
        return Err(invalid());
    }
    match op {
        1 => store(path, peer),
        2 => load(path, peer),
        _ => Err(invalid()),
    }
}
package!(BACKUP, run);
