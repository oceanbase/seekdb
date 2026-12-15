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

//! Process-wide logging. Normal shutdown and fatal errors share the same drain.
mod files;

use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::Mutex;

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::{fmt, prelude::*, reload, Registry};

// Only startup and shutdown touch this lock. Keep it until the bounded
// WorkerGuard drain ends so a second fatal caller cannot abort mid-drain.
static WORKER: Mutex<Option<WorkerGuard>> = Mutex::new(None);

fn drain() {
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    drop(worker.take());
}

#[doc(hidden)]
pub use tracing::error as emit_error;

#[doc(hidden)]
pub fn abort_after_drain() -> ! {
    drain();
    std::process::abort()
}

/// Report a fatal failure, attempt to drain queued logs, then abort the process.
/// Filtering or dropping the event never suppresses termination.
#[macro_export]
macro_rules! fatal {
    ($($fields:tt)+) => {{
        $crate::emit_error!(fatal = true, $($fields)+);
        $crate::abort_after_drain()
    }};
}

pub struct Filter(Targets);

impl FromStr for Filter {
    type Err = io::Error;

    fn from_str(text: &str) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid log level");
        let name = text.trim();
        // LevelFilter also accepts numeric aliases and an empty string.
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(invalid());
        }
        let level = name.parse::<LevelFilter>().map_err(|_| invalid())?;
        Ok(Self(Targets::new().with_default(level)))
    }
}

impl Filter {
    /// Module paths are available to Rust callers only.
    pub fn with_target(self, target: &str, level: tracing::Level) -> Self {
        Self(self.0.with_target(target, level))
    }
}

#[must_use = "hold the logger until all producers have stopped"]
pub struct Logger {
    reload: reload::Handle<Targets, Registry>,
}

impl Drop for Logger {
    fn drop(&mut self) {
        drain();
    }
}

impl Logger {
    pub fn start(
        directory: &Path,
        filter: Filter,
        file_size: u64,
        file_count: u64,
    ) -> io::Result<Self> {
        let output = files::Output::open(directory, file_size, file_count)?;
        let (writer, worker) = NonBlockingBuilder::default()
            .buffered_lines_limit(1024)
            .lossy(true)
            .thread_name("log-writer")
            .finish(output);
        let (layer, reload) = reload::Layer::new(filter.0);
        let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
        tracing_subscriber::registry()
            .with(layer)
            .with(
                fmt::layer()
                    .with_timer(fmt::time::ChronoLocal::new("%Y-%m-%d %H:%M:%S%.6f".into()))
                    .with_writer(writer)
                    .log_internal_errors(false),
            )
            .try_init()
            .map_err(io::Error::other)?;
        *guard = Some(worker);
        Ok(Self { reload })
    }

    pub fn set_filter(&self, filter: Filter) {
        // The subscriber lives for the entire process after try_init succeeds.
        self.reload
            .reload(filter.0)
            .expect("installed log subscriber");
    }
}
