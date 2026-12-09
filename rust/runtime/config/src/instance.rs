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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::variables::{Key, Settings, Value};

pub const PATH: &str = "etc/seekdb.conf";

fn resolve(values: &Values) -> io::Result<Settings> {
    let mut settings = Settings::default();
    for (&key, value) in values {
        key.require_global()?;
        settings.set(key, key.parse(value)?);
    }
    Ok(settings)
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
            && self.effective.get(key).to_string()
                != self
                    .file
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| Settings::default().get(key).to_string())
    }
}

pub struct Config {
    path: PathBuf,
    writer: Mutex<()>,
    snapshot: RwLock<Arc<Snapshot>>,
}

impl Config {
    pub fn install(path: &Path, values: Values) -> io::Result<()> {
        let settings = resolve(&values)?;
        let file = values
            .into_keys()
            .map(|key| (key, settings.get(key).to_string()))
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
        let mut effective = resolve(&file)?;
        for (&key, value) in &mut overrides {
            key.require_global()?;
            let parsed = key.parse(value)?;
            *value = parsed.to_string();
            effective.set(key, parsed);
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
            key.require_global()?;
            if let Some(value) = value {
                file.insert(*key, key.parse(value)?.to_string());
            } else {
                file.remove(key);
            }
        }
        let mut effective = resolve(&file)?;
        // Startup-only and command-line values stay pinned for this process.
        for key in Key::all().filter(|key| key.global()) {
            if key.restart() || current.overrides.contains_key(&key) {
                effective.set(key, current.effective.get(key).clone());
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
    for (line, source) in text.lines().enumerate() {
        let source = source.trim();
        if source.is_empty() || source.starts_with('#') {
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
        key.require_global()
            .map_err(|error| invalid(&error.to_string()))?;
        let value = read_value(value.trim()).map_err(invalid)?;
        let value = key
            .parse(&value)
            .map_err(|error| invalid(&error.to_string()))?;
        if values.insert(key, value.to_string()).is_some() {
            return Err(invalid("duplicate configuration key"));
        }
    }
    Ok(values)
}

fn read_value(source: &str) -> Result<String, &'static str> {
    let Some(quoted) = source.strip_prefix('"') else {
        return Ok(source
            .split('#')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_owned());
    };
    let mut chars = quoted.chars();
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                let rest = chars.as_str().trim_start();
                return if rest.is_empty() || rest.starts_with('#') {
                    Ok(value)
                } else {
                    Err("unexpected text after quoted value")
                };
            }
            '\\' => match chars.next() {
                Some(ch @ ('"' | '\\')) => value.push(ch),
                _ => return Err("invalid quoted escape"),
            },
            ch => value.push(ch),
        }
    }
    Err("unterminated quoted value")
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
            if matches!(key.parse(value)?, Value::Text(_)) {
                let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
                writeln!(file, "{} = \"{escaped}\"", key.name())?;
            } else {
                writeln!(file, "{} = {value}", key.name())?;
            }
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
            (Key::AUTOCOMMIT, Some("off".to_owned())),
            (Key::PORT, Some("70000".to_owned())),
        ];
        assert!(config.update(&changes).is_err());
        assert!(config.snapshot().effective.boolean(Key::AUTOCOMMIT));
        assert!(fs::read_to_string(&path).unwrap().is_empty());
    }

    #[test]
    fn startup_override_never_replaces_the_saved_value() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        Config::install(&path, Values::from([(Key::PORT, "2881".to_owned())])).unwrap();
        let config = Config::open(&path, Values::from([(Key::PORT, "2882".to_owned())])).unwrap();

        config
            .update(&[(Key::PORT, Some("2883".to_owned()))])
            .unwrap();
        let current = config.snapshot();
        assert_eq!(current.effective.port(), 2882);
        assert_eq!(current.file_value(Key::PORT), Some("2883"));
        assert_eq!(current.source(Key::PORT), "COMMAND_LINE");
        assert!(current.pending_restart(Key::PORT));

        let restarted = Config::open(&path, Values::new()).unwrap().snapshot();
        assert_eq!(restarted.effective.port(), 2883);
        assert!(!restarted.pending_restart(Key::PORT));
    }
    #[test]
    fn saved_text_round_trips_spaces_quotes_and_comment_characters() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        Config::install(&path, Values::new()).unwrap();
        let config = Config::open(&path, Values::new()).unwrap();
        let key = Key::named(b"sql_mode").unwrap();
        let value = r#" a #"b"\c "#;
        config.update(&[(key, Some(value.to_owned()))]).unwrap();
        let reopened = Config::open(&path, Values::new()).unwrap();
        assert_eq!(reopened.snapshot().effective.get(key).to_string(), value);
    }
}
