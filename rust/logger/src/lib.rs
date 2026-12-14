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

//! Process-wide logging. The server owns the guard and drops it after its workers.
mod files;

use std::io;
use std::path::Path;
use std::str::FromStr;

use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::{fmt, prelude::*, reload, Registry};

pub struct Filter(Targets);

impl FromStr for Filter {
    type Err = io::Error;

    // Accept a default level followed by optional module overrides. Targets
    // alone would silently treat a misspelled level as a new module name.
    fn from_str(text: &str) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid log filter");
        let level = |s: &str| {
            let name = s.trim();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(invalid());
            }
            name.parse::<LevelFilter>().map_err(|_| invalid())
        };
        let mut parts = text.split(',');
        let mut targets = Targets::new().with_default(level(parts.next().unwrap())?);
        for part in parts {
            let (module, directive) = part.split_once('=').ok_or_else(invalid)?;
            let module = module.trim();
            if !module.split("::").all(|name| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }) {
                return Err(invalid());
            }
            targets = targets.with_target(module, level(directive)?);
        }
        Ok(Self(targets))
    }
}

#[must_use = "hold the logger until all producers have stopped"]
pub struct Logger {
    reload: reload::Handle<Targets, Registry>,
    _worker: WorkerGuard,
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
        tracing_subscriber::registry()
            .with(layer)
            .with(fmt::layer().with_writer(writer).log_internal_errors(false))
            .try_init()
            .map_err(io::Error::other)?;
        Ok(Self {
            reload,
            _worker: worker,
        })
    }

    pub fn set_filter(&self, filter: Filter) {
        // The subscriber lives for the entire process after try_init succeeds.
        self.reload
            .reload(filter.0)
            .expect("installed log subscriber");
    }
}
