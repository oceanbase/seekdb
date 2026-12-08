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
//! Classify storage paths before startup initializes or recovers the engine.

use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupMode {
    Initialize,
    Recover,
    Inconsistent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartupLayout {
    pub mode: StartupMode,
    pub data_file_exists: bool,
    pub redo_empty: bool,
}

pub fn inspect_startup_layout(data_file: &Path, redo_dir: &Path) -> io::Result<StartupLayout> {
    if data_file.as_os_str().is_empty() || redo_dir.as_os_str().is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let data_file_exists = match file_io::metadata(data_file) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let created = prepare_redo_directory(redo_dir)?;
    let directory =
        file_io::Directory::open_with(redo_dir, file_io::BindingRequirement::ResolvedPathAllowed)?;
    let redo_empty = directory.is_empty_without_links()?;
    let mode = match (data_file_exists, redo_empty, created) {
        (false, true, _) => StartupMode::Initialize,
        (true, false, false) => StartupMode::Recover,
        _ => StartupMode::Inconsistent,
    };
    Ok(StartupLayout {
        mode,
        data_file_exists,
        redo_empty,
    })
}

#[cfg(not(windows))]
fn prepare_redo_directory(redo_dir: &Path) -> io::Result<bool> {
    file_io::create_dir_all(redo_dir, 0o755)?;
    Ok(false)
}

#[cfg(windows)]
fn prepare_redo_directory(redo_dir: &Path) -> io::Result<bool> {
    // Preserve provenance for installations whose redo directory disappeared.
    let absolute = file_io::lexical_absolute(redo_dir)?;
    let parent = absolute.parent().ok_or(io::ErrorKind::InvalidInput)?;
    file_io::create_dir_all(parent, 0o755)?;
    match file_io::create_dir(&absolute, 0o755) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(feature = "cxx")]
pub(crate) fn probe_startup_layout(
    data_file: &[u8],
    redo_dir: &[u8],
) -> crate::ffi::StartupLayoutProbe {
    use crate::ffi::{StartupLayoutMode, StartupLayoutProbe};
    use file_io::bridge::legacy_path;

    let result = legacy_path(data_file).and_then(|data_file| {
        let redo_dir = legacy_path(redo_dir)?;
        inspect_startup_layout(&data_file, &redo_dir)
    });
    match result {
        Ok(layout) => StartupLayoutProbe {
            mode: match layout.mode {
                StartupMode::Initialize => StartupLayoutMode::Initialize,
                StartupMode::Recover => StartupLayoutMode::Recover,
                StartupMode::Inconsistent => StartupLayoutMode::Inconsistent,
            },
            data_file_exists: layout.data_file_exists,
            redo_empty: layout.redo_empty,
            message: String::new(),
        },
        Err(error) => StartupLayoutProbe {
            mode: StartupLayoutMode::IoFailure,
            data_file_exists: false,
            redo_empty: false,
            message: error.to_string(),
        },
    }
}
