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

pub type Values = BTreeMap<Key, String>;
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
            Self::Null if matches!(key, Key::CharacterSetResults | Key::NcharacterSetConnection) => {
                Ok(Value::Charset(None))
            }
            Self::Null => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} does not accept NULL", key.name()),
            )),
        }
    }
}

fn parse_inputs(values: &Values) -> io::Result<FileValues> {
    values
        .iter()
        .map(|(&key, value)| {
            key.require_writable(true)?;
            Ok((key, key.parse(value)?))
        })
        .collect()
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

    pub fn pending_restart(&self, key: Key) -> bool {
        // A command-line override alone is not a pending file change.
        key.restart()
            && self.startup_file.get(&key) != self.file.get(&key)
            && self.effective.get(key) != self.file.get(&key).unwrap_or_else(|| key.default_value())
    }
}

type ChangeHandler = Box<dyn Fn(&Settings, &Settings) + Send + Sync>;

pub struct FileSetting {
    pub line: usize,
    pub name: String,
    pub setting: Option<String>,
    pub applied: bool,
    pub error: Option<String>,
}

pub struct Config {
    on_change: Option<ChangeHandler>,
    path: PathBuf,
    writer: Mutex<()>,
    snapshot: RwLock<Arc<Snapshot>>,
}

impl Config {
    pub fn open(path: &Path, overrides: Values) -> io::Result<Self> {
        let overrides = parse_inputs(&overrides)?;
        if !path.try_exists()? {
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("configuration path needs a parent"))?;
            fs::create_dir_all(parent)?;
            // Another starter may have created the file since the existence check.
            match File::create_new(path) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            // Persist the new directory before later writes sync its entries.
            if let Some(root) = parent.parent() {
                let root = if root.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    root
                };
                File::open(root)?.sync_all()?;
            }
        }
        let file = parse(&fs::read_to_string(path)?)?;
        if let (Some(saved), Some(requested)) = (
            file.get(&Key::DataDirectory),
            overrides.get(&Key::DataDirectory),
        ) {
            if saved != requested {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "data_directory conflicts with the saved directory",
                ));
            }
        }
        let mut effective = Settings::from_values(file.clone());
        for (&key, value) in &overrides {
            effective.set(key, value.clone());
        }
        let startup_file = file
            .iter()
            .filter(|(key, _)| key.restart())
            .map(|(&key, value)| (key, value.clone()))
            .collect();
        Ok(Self {
            on_change: None,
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

    /// Run after publication in writer order, outside the snapshot lock.
    pub fn on_change(&mut self, handler: impl Fn(&Settings, &Settings) + Send + Sync + 'static) {
        self.on_change = Some(Box::new(handler));
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot.read().expect("configuration snapshot lock"))
    }

    /// Inspect the file on disk without publishing it as the active configuration.
    pub fn file_settings(&self) -> io::Result<(PathBuf, Vec<FileSetting>)> {
        let snapshot = self.snapshot();
        let path = self.path.canonicalize()?;
        let contents = fs::read_to_string(&path)?;
        let mut rows = Vec::new();
        let mut invalid = false;
        for entry in entries(&contents) {
            let error = match entry.parsed {
                Ok((key, value)) if key.restart() && snapshot.effective.get(key) != &value => {
                    Some(format!("{} requires a server restart", key.name()))
                }
                Ok(_) => None,
                Err(message) => {
                    invalid = true;
                    Some(message)
                }
            };
            rows.push(FileSetting {
                line: entry.line,
                name: entry.name.to_owned(),
                setting: entry.setting,
                applied: error.is_none(),
                error,
            });
        }
        if invalid {
            for row in &mut rows {
                row.applied = false;
            }
        }
        Ok((path, rows))
    }

    /// Save the initial --data-directory only after storage has opened successfully.
    /// Other command-line options (in particular the port) remain transient.
    pub fn save_data_directory(&self) -> io::Result<()> {
        let current = self.snapshot();
        let key = Key::DataDirectory;
        if current.overrides.contains_key(&key) && current.file_value(key).is_none() {
            let value = Input::Text(current.effective.text(key).to_owned());
            self.apply(&[Change::new(key, Some(value))], true)?;
        }
        Ok(())
    }

    pub fn update(&self, changes: &[Change]) -> io::Result<()> {
        self.apply(changes, false)
    }

    fn apply(&self, changes: &[Change], startup: bool) -> io::Result<()> {
        let _writer = self.writer.lock().expect("configuration writer lock");
        let current = self.snapshot();
        // Preserve unrelated edits and validate the entire batch before publication.
        let mut file = parse(&fs::read_to_string(&self.path)?)?;
        for change in changes {
            let key = change.key;
            key.require_writable(startup)?;
            if let Some(value) = &change.value {
                file.insert(key, value.parse(key)?);
            } else {
                file.remove(&key);
            }
        }

        let mut effective = Settings::from_values(file.clone());
        // Restart-only values and command-line overrides stay fixed until restart.
        for key in Key::all().filter(|key| key.restart() || current.overrides.contains_key(key)) {
            effective.set(key, current.effective.get(key).clone());
        }
        let durability = persist(&self.path, &file)?;
        *self.snapshot.write().expect("configuration snapshot lock") = Arc::new(Snapshot {
            effective,
            file,
            overrides: current.overrides.clone(),
            startup_file: current.startup_file.clone(),
        });
        if let Some(on_change) = &self.on_change {
            on_change(&current.effective, &self.snapshot().effective);
        }
        durability.map_err(|error| {
            io::Error::other(format!(
                "configuration replaced but its durability is uncertain: {error}"
            ))
        })
    }
}

struct Entry<'a> {
    line: usize,
    name: &'a str,
    setting: Option<String>,
    parsed: Result<(Key, Value), String>,
}

fn entries(text: &str) -> impl Iterator<Item = Entry<'_>> {
    let mut seen = BTreeSet::new();
    text.lines().enumerate().filter_map(move |(line, source)| {
        let source = source.trim();
        if source.is_empty() || source.starts_with('#') {
            return None;
        }
        let (name, raw) = source
            .split_once('=')
            .map_or((source, None), |(name, value)| {
                (name.trim(), Some(value.trim()))
            });
        let mut setting = None;
        let parsed = (|| {
            let raw = raw.ok_or("expected key = value")?;
            let decoded = setting.insert(read_value(raw)?);
            let key = Key::named(name.as_bytes()).ok_or("unknown configuration key")?;
            key.require_writable(true).map_err(|err| err.to_string())?;
            let input = if !raw.starts_with('"') && decoded.eq_ignore_ascii_case("NULL") {
                Input::Null
            } else {
                Input::Text(decoded.clone())
            };
            let value = input.parse(key).map_err(|error| {
                if key.is_collation() {
                    format!("{error}. Only C is supported. Migrate legacy databases before changing this setting")
                } else {
                    error.to_string()
                }
            })?;
            if !seen.insert(key) {
                return Err("duplicate configuration key".to_owned());
            }
            Ok((key, value))
        })();
        Some(Entry {
            line: line + 1,
            name,
            setting,
            parsed,
        })
    })
}

fn parse(text: &str) -> io::Result<FileValues> {
    entries(text)
        .map(|entry| {
            entry.parsed.map_err(|message| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("line {}: {message}", entry.line),
                )
            })
        })
        .collect()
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
                Some('n') => value.push('\n'),
                Some('r') => value.push('\r'),
                _ => return Err("invalid quoted escape"),
            },
            ch => value.push(ch),
        }
    }
    Err("unterminated quoted value")
}

fn persist(path: &Path, values: &FileValues) -> io::Result<io::Result<()>> {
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
            if let Value::Text(value) = value {
                let escaped = value
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r");
                writeln!(file, "{} = \"{escaped}\"", key.name())?;
            } else {
                writeln!(file, "{} = {value}", key.name())?;
            }
        }
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if published.is_err() {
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
    fn old_config_is_rejected_and_aliases_are_saved_as_canonical_names() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        Config::open(&path, Values::new()).unwrap();
        for option in [
            "collation_connection = 224",
            "character_set_client = 45",
            "collation_server = utf8mb4_general_ci",
            "collation_connection = utf8mb4_bin",
        ] {
            fs::write(&path, option).unwrap();
            assert!(Config::open(&path, Values::new()).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), option);
        }
        fs::write(
            &path,
            "collation_connection = C\ncharacter_set_client = utf8\n",
        )
        .unwrap();
        let config = Config::open(&path, Values::new()).unwrap();
        let key = Key::CollationConnection;
        config
            .update(&[Change::new(key, Some(Input::Text("c".to_owned())))])
            .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.lines().any(|line| line == "collation_connection = C"));
        assert!(saved
            .lines()
            .any(|line| line == "character_set_client = utf8mb4"));
        let reopened = Config::open(&path, Values::new()).unwrap();
        assert_eq!(
            reopened.snapshot().effective.get(key),
            &key.parse("C").unwrap()
        );
    }

    #[test]
    fn first_start_keeps_command_line_values_out_of_the_file() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        let config = Config::open(&path, Values::from([(Key::Port, "2882".into())])).unwrap();
        assert_eq!(config.snapshot().effective.port(), 2882);
        assert!(!config.snapshot().pending_restart(Key::Port));
        assert!(fs::read(&path).unwrap().is_empty());
        let restarted = Config::open(&path, Values::new()).unwrap().snapshot();
        assert_eq!(restarted.effective.port(), 5432);
        assert_eq!(restarted.source(Key::Port), "default");
    }

    #[test]
    fn failed_batch_leaves_the_file_and_live_snapshot_unchanged() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        let config = Config::open(&path, Values::new()).unwrap();

        let changes = [
            Change::new(Key::Autocommit, Some(Input::Text("off".to_owned()))),
            Change::new(Key::Port, Some(Input::Text("70000".to_owned()))),
        ];
        assert!(config.update(&changes).is_err());
        assert!(config.snapshot().effective.boolean(Key::Autocommit));
        assert!(fs::read_to_string(&path).unwrap().is_empty());
    }

    #[test]
    fn dynamic_changes_and_resets_survive_restart() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        let key = Key::SyslogLevel;
        let config = Config::open(&path, Values::new()).unwrap();
        for (value, expected) in [(Some(Input::Text("DEBUG".into())), "DEBUG"), (None, "INFO")] {
            config.update(&[Change::new(key, value)]).unwrap();
            let current = config.snapshot();
            assert_eq!(current.effective.text(key), expected);
            assert!(!current.pending_restart(key));
            let reopened = Config::open(&path, Values::new()).unwrap();
            assert_eq!(reopened.snapshot().effective.text(key), expected);
        }
    }

    #[test]
    fn startup_override_never_replaces_the_saved_value() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "port = 2881\n").unwrap();
        let config = Config::open(&path, Values::from([(Key::Port, "2882".to_owned())])).unwrap();

        config
            .update(&[Change::new(
                Key::Port,
                Some(Input::Text("2883".to_owned())),
            )])
            .unwrap();
        let current = config.snapshot();
        assert_eq!(current.effective.port(), 2882);
        assert_eq!(current.file_value(Key::Port), Some(&Value::Integer(2883)));
        assert_eq!(current.source(Key::Port), "command line");
        assert!(current.pending_restart(Key::Port));

        let restarted = Config::open(&path, Values::new()).unwrap().snapshot();
        assert_eq!(restarted.effective.port(), 2883);
        assert!(!restarted.pending_restart(Key::Port));
    }

    #[test]
    fn null_cannot_clear_a_saved_setting() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        let key = Key::SyslogLevel;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "syslog_level = DEBUG\n").unwrap();
        let config = Config::open(&path, Values::new()).unwrap();
        assert!(config
            .update(&[Change::new(key, Some(Input::Null))])
            .is_err());
        let reopened = Config::open(&path, Values::new()).unwrap();
        assert_eq!(reopened.snapshot().effective.text(key), "DEBUG");
    }

    #[test]
    fn module_filters_are_invalid_in_configuration_sources() {
        let directory = Directory::new();
        let path = directory.0.join(PATH);
        let value = "INFO,engine=DEBUG";
        let args = Values::from([(Key::SyslogLevel, value.into())]);
        assert!(Config::open(&path, args).is_err());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("syslog_level = {value}\n")).unwrap();
        assert!(Config::open(&path, Values::new()).is_err());
    }
}
