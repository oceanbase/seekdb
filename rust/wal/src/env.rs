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

use crate::format::{Error, Result, SegmentSize};
use crate::stream::{directory_is_empty, sync_directory, BaseInfo, Stream};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

struct State {
    stream: Option<Stream>,
    running: bool,
}

pub struct Env {
    directory: PathBuf,
    disk_soft_target: AtomicU64,
    state: Mutex<State>,
}

impl Env {
    pub fn new(directory: impl Into<PathBuf>, disk_soft_target: u64) -> Self {
        Self {
            directory: directory.into(),
            disk_soft_target: AtomicU64::new(disk_soft_target),
            state: Mutex::new(State {
                stream: None,
                running: false,
            }),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| Error::Io)
    }

    fn stream_directory(&self) -> PathBuf {
        self.directory.clone()
    }

    pub fn start(&self) -> Result<()> {
        if self.directory.as_os_str().is_empty() {
            return Err(Error::Invalid);
        }
        let mut state = self.lock()?;
        if state.running {
            return Ok(());
        }
        let directory = self.stream_directory();
        if !directory.try_exists()? {
            return Err(Error::NotFound);
        }
        let stream = if directory_is_empty(&directory)? {
            None
        } else {
            Some(Stream::open(directory)?)
        };
        state.stream = stream;
        state.running = true;
        Ok(())
    }

    pub fn stop(&self) {
        if let Ok(mut state) = self.lock() {
            state.running = false;
            if let Some(stream) = &state.stream {
                let _ = stream.close();
            }
        }
    }

    pub fn create(&self, base: BaseInfo, ref_scn: u64) -> Result<Stream> {
        self.create_with_segment_size(base, ref_scn, SegmentSize::Standard)
    }

    pub fn create_with_segment_size(
        &self,
        base: BaseInfo,
        ref_scn: u64,
        segment: SegmentSize,
    ) -> Result<Stream> {
        let mut state = self.lock()?;
        if !state.running {
            return Err(Error::Closed);
        }
        let directory = self.stream_directory();
        if state.stream.is_some() {
            return Err(Error::Duplicate);
        }
        if !directory.try_exists()? {
            return Err(Error::NotFound);
        }
        if !directory_is_empty(&directory)? {
            return Err(Error::Duplicate);
        }
        let stream = match Stream::create_with_segment_size(&directory, base, ref_scn, segment) {
            Ok(stream) => stream,
            Err(error) => {
                let _ = clear_directory(&directory);
                let _ = sync_directory(&directory);
                return Err(error);
            }
        };
        state.stream = Some(stream.clone());
        Ok(stream)
    }

    pub fn open(&self) -> Result<Stream> {
        let state = self.lock()?;
        if !state.running {
            return Err(Error::Closed);
        }
        state.stream.clone().ok_or(Error::NotFound)
    }

    pub fn remove(&self) -> Result<()> {
        let mut state = self.lock()?;
        if !state.running {
            return Err(Error::Closed);
        }
        if let Some(stream) = state.stream.take() {
            stream.close()?;
        }
        clear_directory(&self.directory)?;
        sync_directory(&self.directory)?;
        Ok(())
    }

    pub fn disk_usage(&self) -> Result<(u64, u64)> {
        let state = self.lock()?;
        let used = match &state.stream {
            Some(stream) => stream.progress()?.used_disk,
            None => 0,
        };
        Ok((used, self.disk_soft_target()))
    }

    pub fn update_disk_soft_target(&self, disk_soft_target: u64) {
        self.disk_soft_target
            .store(disk_soft_target, Ordering::Release);
    }

    pub fn disk_soft_target(&self) -> u64 {
        self.disk_soft_target.load(Ordering::Acquire)
    }
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path)?,
        Ok(_) => fs::remove_file(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn clear_directory(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        remove_path_if_exists(&entry?.path())?;
    }
    Ok(())
}
