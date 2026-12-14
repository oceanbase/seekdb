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

//! Only the logging worker touches the file and its pending bytes.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use file_io::FileIdentity;

const ACTIVE: &str = "seekdb.log";
const BUFFER: usize = 64 * 1024;

pub(super) struct Output {
    directory: PathBuf,
    file: File,
    size: u64,
    limit: u64,
    count: u64,
    last_archive: u64,
    last_check: Instant,
    pending: Vec<u8>,
}

fn open_active(directory: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(ACTIVE))
}

impl Output {
    pub fn open(directory: &Path, limit: u64, count: u64) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        let file = open_active(directory)?;
        let mut output = Self {
            directory: directory.to_owned(),
            size: file.metadata()?.len(),
            file,
            limit,
            count,
            last_archive: 0,
            last_check: Instant::now(),
            pending: Vec::new(),
        };
        output.prune()?;
        Ok(output)
    }

    fn prune(&mut self) -> io::Result<()> {
        let mut archives = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix("seekdb.log.")) else {
                continue;
            };
            if suffix.len() == 20 && suffix.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(id) = suffix.parse::<u64>() {
                    self.last_archive = self.last_archive.max(id);
                    archives.push(entry.path());
                }
            }
        }
        if self.count > 0 {
            archives.sort_unstable();
            // The active file counts toward the limit.
            let remove = (archives.len() + 1).saturating_sub(self.count as usize);
            for path in archives.into_iter().take(remove) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.last_archive = self
            .last_archive
            .checked_add(1)
            .ok_or_else(|| io::Error::other("archive sequence exhausted"))?;
        let archive = self
            .directory
            .join(format!("{ACTIVE}.{:020}", self.last_archive));
        let active = self.directory.join(ACTIVE);
        fs::rename(&active, &archive)?;
        self.file = open_active(&self.directory).inspect_err(|_| {
            let _ = fs::rename(&archive, &active);
        })?;
        self.size = 0;
        if self.count > 0 {
            self.prune()?;
        }
        Ok(())
    }

    fn check_file(&mut self) -> io::Result<()> {
        let path = self.directory.join(ACTIVE);
        if FileIdentity::at(&path).ok() != Some(FileIdentity::of(&self.file)?) {
            self.file = open_active(&self.directory)?;
        }
        self.size = self.file.metadata()?.len();
        self.last_check = Instant::now();
        Ok(())
    }
}

impl Write for Output {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        if self.last_check.elapsed() >= Duration::from_secs(5) {
            self.flush()?;
            self.check_file()?;
        }
        // Keep an individual event intact even when it exceeds the limit.
        if self.size > 0 && self.size.saturating_add(line.len() as u64) > self.limit {
            self.flush()?;
            self.rotate()?;
        }
        if self.pending.len() + line.len() > BUFFER {
            self.flush()?;
        }
        if line.len() >= BUFFER {
            self.file.write_all(line)?;
        } else {
            self.pending.extend_from_slice(line);
        }
        self.size += line.len() as u64;
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // A failed batch is discarded, never retried on a later flush.
        if self.file.write_all(&self.pending).is_err() {
            self.size = self.file.metadata().map_or(0, |m| m.len());
        }
        self.pending.clear();
        Ok(())
    }
}
