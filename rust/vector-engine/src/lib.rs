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

//! Native vector-index engine. Host and backend adapters stay below this API.

mod async_task;
mod bridge;
mod budget;
mod build_helper;
mod cache;
mod kmeans;
mod maintenance;
mod memdata;
mod resource;
mod runtime;
mod schedule;
mod trainer;
mod training_registry;
mod vsag;

pub use async_task::AsyncTaskRegistry;
pub use budget::{MemoryBudget, Reservation};
pub use build_helper::{BuildHelperConfig, BuildHelperKind, VectorBuildHelper};
pub use cache::{
    CacheConfig, CacheKind, CacheLease, CacheRegistryError, CacheStatus, IvfCacheRegistry,
    IvfCentroidCache,
};
pub use maintenance::{AdapterMaintenance, ReloadGuard};
pub use memdata::{IndexMemData, ReadPath, VidBound};
pub use resource::ResourceManager;
pub use runtime::VectorRuntime;
pub use schedule::{
    MemDataSyncDecision, MemDataTask, MemDataTaskCounts, MemDataTaskExecutionGuard,
    MemDataTaskLease, MemDataTaskRegistry, MemDataTaskScheduleDecision, MemDataTaskScheduleGuard,
    MemDataTaskSnapshot, MemDataTaskState, ScheduleSnapshot, ScheduleState, ScheduleStatus,
    NON_MEMDATA_TASK_CYCLE_MAX,
};
pub use trainer::{
    CenterConfig, CenterSet, Distance, PqConfig, Sq8Metadata, Sq8Trainer, Trainer, TrainingOutput,
    TrainingSpec,
};
pub use vsag::{
    IndexConfig, IndexType, RefineType, SearchFilter, SearchOptions, SearchResult, SparseBatch,
    SparseSearchOptions, VsagError, VsagErrorKind, VsagIndex, VsagResult,
};

use std::fmt;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub enum Error {
    InvalidConfiguration(&'static str),
    DimensionMismatch { expected: usize, actual: usize },
    EmptySamples,
    OutOfMemory,
    Cancelled,
    InvalidState(&'static str),
    IndexOutOfBounds,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) => {
                write!(formatter, "invalid configuration: {message}")
            }
            Self::DimensionMismatch { expected, actual } => {
                write!(
                    formatter,
                    "dimension mismatch: expected {expected}, got {actual}"
                )
            }
            Self::EmptySamples => formatter.write_str("no training samples"),
            Self::OutOfMemory => formatter.write_str("vector memory budget exhausted"),
            Self::Cancelled => formatter.write_str("vector training cancelled"),
            Self::InvalidState(message) => formatter.write_str(message),
            Self::IndexOutOfBounds => formatter.write_str("vector index out of bounds"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests;
