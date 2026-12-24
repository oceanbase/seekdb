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

//! Values and snapshots shared by configuration storage and SQL sessions.

mod settings;
mod session;
mod time_zone;
pub use session::{SessionSettings, Source};
pub use settings::{Isolation, Key, Settings, Value};
pub use time_zone::TimeZone;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

type FileValues = BTreeMap<Key, Value>;

pub struct Change {
    pub key: Key,
    pub value: Option<Input>,
}

impl Change {
    pub fn new(key: Key, value: Option<Input>) -> Self {
        Self { key, value }
    }
}

pub enum Input {
    Text(String),
    Null,
}

impl Input {
    pub fn parse(&self, key: Key) -> io::Result<Value> {
        match self {
            Self::Text(text) => key.parse(text),
            Self::Null => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} does not accept NULL", key.name()),
            )),
        }
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub effective: Settings,
    file: FileValues,
    overrides: FileValues,
    startup_file: FileValues,
}

impl Snapshot {
    pub fn file_value(&self, key: Key) -> Option<&Value> {
        self.file.get(&key)
    }

    pub fn source(&self, key: Key) -> &'static str {
        if self.overrides.contains_key(&key) {
            return "command line";
        }
        let from_file = if key.restart() {
            self.startup_file.contains_key(&key)
        } else {
            self.file.contains_key(&key)
        };
        if from_file {
            "configuration file"
        } else {
            "default"
        }
    }

    /// Compare requested settings, since a configured port of zero resolves to a real port.
    pub fn requires_restart(&self, key: Key, value: &Value) -> bool {
        key.restart()
            && self
                .overrides
                .get(&key)
                .or_else(|| self.startup_file.get(&key))
                .unwrap_or_else(|| key.default_value())
                != value
    }

    pub fn set_bound_port(&mut self, port: u16) {
        self.effective.set(Key::Port, Value::Integer(port.into()));
    }

    pub fn pending_restart(&self, key: Key) -> bool {
        // A command-line override alone is not a pending file change.
        self.startup_file.get(&key) != self.file.get(&key)
            && self.requires_restart(key, self.file.get(&key).unwrap_or_else(|| key.default_value()))
    }
}

pub struct FileSetting {
    pub line: usize,
    pub name: String,
    pub setting: Option<String>,
    pub applied: bool,
    pub error: Option<String>,
}

/// The session sees published values and may request a validated update.
pub trait Configuration: Send + Sync {
    fn snapshot(&self) -> Arc<Snapshot>;
    fn update(&self, changes: &[Change]) -> io::Result<()>;
    fn reset_all(&self) -> io::Result<()>;
    fn file_settings(&self) -> io::Result<(PathBuf, Vec<FileSetting>)>;
}

impl Snapshot {
    pub fn initial(file: FileValues, overrides: FileValues) -> Self {
        let mut effective = Settings::from_values(&file);
        for (&key, value) in &overrides {
            effective.set(key, value.clone());
        }
        let startup_file = file
            .iter()
            .filter(|(key, _)| key.restart())
            .map(|(&key, value)| (key, value.clone()))
            .collect();
        Self {
            effective,
            file,
            overrides,
            startup_file,
        }
    }

    pub fn has_override(&self, key: Key) -> bool {
        self.overrides.contains_key(&key)
    }

    pub fn updated(&self, file: FileValues) -> Self {
        let mut effective = Settings::from_values(&file);
        // Restart-only values and command-line overrides stay fixed until restart.
        for key in Key::all().filter(|key| key.restart() || self.overrides.contains_key(key)) {
            effective.set(key, self.effective.get(key).clone());
        }
        Self {
            effective,
            file,
            overrides: self.overrides.clone(),
            startup_file: self.startup_file.clone(),
        }
    }
}
