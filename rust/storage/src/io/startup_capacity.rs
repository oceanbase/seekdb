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

use crate::io::FileSize;
use file_io::UsableSpace;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupDisk {
    Data,
    Redo { minimum_automatic_bytes: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartupDiskBudget {
    pub bytes: u64,
    pub percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupDiskError {
    InvalidMeasurement,
    InvalidPercent,
    InsufficientRedoCapacity,
}

/// Resolve the configured extent from one filesystem observation.
pub fn startup_disk_budget(
    disk: StartupDisk,
    space: UsableSpace,
    shared_volume: bool,
    requested: Option<FileSize>,
) -> Result<StartupDiskBudget, StartupDiskError> {
    if space.available > space.total {
        return Err(StartupDiskError::InvalidMeasurement);
    }
    if let Some(FileSize::Bytes(bytes)) = requested {
        return Ok(StartupDiskBudget {
            bytes,
            percent: None,
        });
    }
    let default_percent = match (disk, shared_volume) {
        (_, false) => 90,
        (StartupDisk::Data, true) => 60,
        (StartupDisk::Redo { .. }, true) => 30,
    };
    let percent = match requested {
        Some(FileSize::DiskPercentage(percent @ 1..=99)) => percent,
        None => default_percent,
        _ => return Err(StartupDiskError::InvalidPercent),
    };
    let limit = match disk {
        StartupDisk::Data => space.total,
        StartupDisk::Redo { .. } => space.available,
    };
    let bytes = (u128::from(limit) * u128::from(percent) / 100) as u64;
    if let StartupDisk::Redo {
        minimum_automatic_bytes,
    } = disk
    {
        if bytes < minimum_automatic_bytes {
            return Err(StartupDiskError::InsufficientRedoCapacity);
        }
    }
    Ok(StartupDiskBudget {
        bytes,
        percent: Some(percent),
    })
}
