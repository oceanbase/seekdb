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

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub const PATH: &str = "etc/seekdb.conf";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Key {
    Port,
    ListenAddress,
    Autocommit,
    TransactionIsolation,
    TransactionReadOnly,
    MaintenanceIntervalMs,
}

impl Key {
    pub const ALL: [Self; 6] = [
        Self::Port,
        Self::ListenAddress,
        Self::Autocommit,
        Self::TransactionIsolation,
        Self::TransactionReadOnly,
        Self::MaintenanceIntervalMs,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Port => "port",
            Self::ListenAddress => "listen_address",
            Self::Autocommit => "autocommit",
            Self::TransactionIsolation => "transaction_isolation",
            Self::TransactionReadOnly => "transaction_read_only",
            Self::MaintenanceIntervalMs => "maintenance_interval_ms",
        }
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|key| key.name().as_bytes().eq_ignore_ascii_case(name))
    }

    fn restart(self) -> bool {
        matches!(self, Self::Port | Self::ListenAddress)
    }
}

#[derive(Clone, Copy)]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
}

#[derive(Clone)]
pub struct Settings {
    pub address: SocketAddr,
    pub autocommit: bool,
    pub isolation: Isolation,
    pub read_only: bool,
    pub maintenance_interval: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            address: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 2881),
            autocommit: true,
            isolation: Isolation::RepeatableRead,
            read_only: false,
            maintenance_interval: Duration::from_secs(1),
        }
    }
}

fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Some(true),
        "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

impl Settings {
    pub fn single(key: Key, value: &str) -> io::Result<Self> {
        let mut settings = Self::default();
        settings.apply(key, value)?;
        Ok(settings)
    }

    fn apply(&mut self, key: Key, value: &str) -> io::Result<()> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid value for {}", key.name()),
            )
        };
        match key {
            Key::Port => self.address.set_port(
                value
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(invalid)?,
            ),
            Key::ListenAddress => self
                .address
                .set_ip(value.parse::<IpAddr>().map_err(|_| invalid())?),
            Key::Autocommit => self.autocommit = boolean(value).ok_or_else(invalid)?,
            Key::TransactionIsolation => {
                self.isolation = match value.to_ascii_uppercase().replace(' ', "-").as_str() {
                    "READ-COMMITTED" => Isolation::ReadCommitted,
                    "REPEATABLE-READ" => Isolation::RepeatableRead,
                    _ => return Err(invalid()),
                }
            }
            Key::TransactionReadOnly => self.read_only = boolean(value).ok_or_else(invalid)?,
            Key::MaintenanceIntervalMs => {
                let millis = value
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| (1..=86_400_000).contains(ms))
                    .ok_or_else(invalid)?;
                self.maintenance_interval = Duration::from_millis(millis);
            }
        }
        Ok(())
    }

    pub fn value(&self, key: Key) -> String {
        match key {
            Key::Port => self.address.port().to_string(),
            Key::ListenAddress => self.address.ip().to_string(),
            Key::Autocommit => self.autocommit.to_string(),
            Key::TransactionIsolation => match self.isolation {
                Isolation::ReadCommitted => "READ-COMMITTED",
                Isolation::RepeatableRead => "REPEATABLE-READ",
            }
            .to_owned(),
            Key::TransactionReadOnly => self.read_only.to_string(),
            Key::MaintenanceIntervalMs => self.maintenance_interval.as_millis().to_string(),
        }
    }

    fn resolve(values: &BTreeMap<Key, String>) -> io::Result<Self> {
        let mut settings = Self::default();
        for (&key, value) in values {
            settings.apply(key, value)?;
        }
        Ok(settings)
    }
}

pub type Values = BTreeMap<Key, String>;

pub struct Snapshot {
    pub effective: Settings,
    file: Values,
    overrides: Values,
    startup_file: BTreeSet<Key>,
}

impl Snapshot {
    pub fn file_value(&self, key: Key) -> Option<&str> {
        self.file.get(&key).map(String::as_str)
    }

    pub fn source(&self, key: Key) -> &'static str {
        if self.overrides.contains_key(&key) {
            "COMMAND_LINE"
        } else if if key.restart() {
            self.startup_file.contains(&key)
        } else {
            self.file.contains_key(&key)
        } {
            "FILE"
        } else {
            "DEFAULT"
        }
    }

    pub fn pending_restart(&self, key: Key) -> bool {
        (key.restart() || self.overrides.contains_key(&key))
            && self.effective.value(key)
                != self
                    .file
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| Settings::default().value(key))
    }
}

pub struct Config {
    path: PathBuf,
    writer: Mutex<()>,
    snapshot: RwLock<Arc<Snapshot>>,
}

impl Config {
    pub fn install(path: &Path, values: Values) -> io::Result<()> {
        let settings = Settings::resolve(&values)?;
        let file = values
            .into_keys()
            .map(|key| (key, settings.value(key)))
            .collect();
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("configuration path needs a parent"))?;
        fs::create_dir_all(parent)?;
        persist(path, &file, true)??;
        if let Some(directory) = parent.parent() {
            let directory = if directory.as_os_str().is_empty() {
                Path::new(".")
            } else {
                directory
            };
            File::open(directory)?.sync_all()?;
        }
        Ok(())
    }

    pub fn open(path: &Path, mut overrides: Values) -> io::Result<Self> {
        let file = parse(&fs::read_to_string(path)?)?;
        let mut effective = Settings::resolve(&file)?;
        for (&key, value) in &mut overrides {
            effective.apply(key, value)?;
            *value = effective.value(key);
        }
        let startup_file = file.keys().copied().filter(|key| key.restart()).collect();
        Ok(Self {
            path: path.to_owned(),
            writer: Mutex::new(()),
            snapshot: RwLock::new(Arc::new(Snapshot {
                effective,
                file,
                overrides,
                startup_file,
            })),
        })
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot.read().expect("configuration snapshot lock"))
    }

    pub fn update(&self, changes: &[(Key, Option<String>)]) -> io::Result<()> {
        let _writer = self.writer.lock().expect("configuration writer lock");
        let current = self.snapshot();
        // Retain changes an administrator made to unrelated entries on disk.
        let mut file = parse(&fs::read_to_string(&self.path)?)?;
        for (key, value) in changes {
            if let Some(value) = value {
                file.insert(*key, Settings::single(*key, value)?.value(*key));
            } else {
                file.remove(key);
            }
        }
        let mut effective = Settings::resolve(&file)?;
        // Startup-only and command-line values stay pinned for this process.
        for key in Key::ALL {
            if key.restart() || current.overrides.contains_key(&key) {
                effective.apply(key, &current.effective.value(key))?;
            }
        }
        let durability = persist(&self.path, &file, false)?;
        *self.snapshot.write().expect("configuration snapshot lock") = Arc::new(Snapshot {
            effective,
            file,
            overrides: current.overrides.clone(),
            startup_file: current.startup_file.clone(),
        });
        durability.map_err(|error| {
            io::Error::other(format!(
                "configuration replaced but its durability is uncertain: {error}"
            ))
        })
    }
}

fn parse(text: &str) -> io::Result<Values> {
    let mut values = BTreeMap::new();
    let mut settings = Settings::default();
    for (line, source) in text.lines().enumerate() {
        let source = source
            .split_once('#')
            .map_or(source, |(value, _)| value)
            .trim();
        if source.is_empty() {
            continue;
        }
        let invalid = |message: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("line {}: {message}", line + 1),
            )
        };
        let (name, value) = source
            .split_once('=')
            .ok_or_else(|| invalid("expected key = value"))?;
        let key = Key::named(name.trim().as_bytes())
            .ok_or_else(|| invalid("unknown configuration key"))?;
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value);
        settings
            .apply(key, value)
            .map_err(|error| invalid(&error.to_string()))?;
        if values.insert(key, settings.value(key)).is_some() {
            return Err(invalid("duplicate configuration key"));
        }
    }
    Ok(values)
}

fn persist(path: &Path, values: &Values, install: bool) -> io::Result<io::Result<()>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("configuration path needs a parent"))?;
    let directory = File::open(parent)?;
    let (mut file, temporary) = loop {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".seekdb.conf.{}.{sequence}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => break (file, temporary),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let published = (|| {
        for (key, value) in values {
            writeln!(file, "{} = {value}", key.name())?;
        }
        file.sync_all()?;
        if install {
            fs::hard_link(&temporary, path)
        } else {
            fs::rename(&temporary, path)
        }
    })();
    if install || published.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    published?;
    Ok(directory.sync_all())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "instance-config-{}-{}",
                    std::process::id(),
                    SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("{error}"),
                }
            }
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn failed_batch_leaves_the_file_and_live_snapshot_unchanged() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        Config::install(&path, Values::new()).unwrap();
        let config = Config::open(&path, Values::new()).unwrap();

        let changes = [
            (Key::Autocommit, Some("off".to_owned())),
            (Key::Port, Some("70000".to_owned())),
        ];
        assert!(config.update(&changes).is_err());
        assert!(config.snapshot().effective.autocommit);
        assert!(fs::read_to_string(&path).unwrap().is_empty());
    }

    #[test]
    fn startup_override_never_replaces_the_saved_value() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        Config::install(&path, Values::from([(Key::Port, "2881".to_owned())])).unwrap();
        let config = Config::open(&path, Values::from([(Key::Port, "2882".to_owned())])).unwrap();

        config
            .update(&[(Key::Port, Some("2883".to_owned()))])
            .unwrap();
        let current = config.snapshot();
        assert_eq!(current.effective.address.port(), 2882);
        assert_eq!(current.file_value(Key::Port), Some("2883"));
        assert_eq!(current.source(Key::Port), "COMMAND_LINE");
        assert!(current.pending_restart(Key::Port));

        let restarted = Config::open(&path, Values::new()).unwrap().snapshot();
        assert_eq!(restarted.effective.address.port(), 2883);
        assert!(!restarted.pending_restart(Key::Port));
    }
}
