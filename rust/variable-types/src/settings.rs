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

use crate::Snapshot;
use charset::{CharacterSet, TextCollation};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Dynamic,
    Restart,
    Bootstrap,
    SessionDefault,
    ReadOnly,
}

struct Definition {
    key: Key,
    name: &'static str,
    mode: Mode,
    default: Value,
    kind: Kind,
}

macro_rules! settings {
    ($($key:ident => $name:ident: $mode:ident, $ty:ident($value:expr) $({ $($field:ident: $arg:expr),+ })?;)+) => {
        #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
        pub enum Key { $($key,)+ }

        static CATALOG: &[Definition] = &[$(Definition {
            key: Key::$key,
            name: stringify!($name),
            mode: Mode::$mode,
            default: Value::$ty($value),
            kind: Kind::$ty $({ $($field: $arg),+ })?,
        },)+];

        const _: () = validate(CATALOG);
    };
}

const fn validate(entries: &[Definition]) {
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        if i > 0 {
            let a = entries[i - 1].name.as_bytes();
            let b = entry.name.as_bytes();
            let mut j = 0;
            while j < a.len() && j < b.len() && a[j] == b[j] {
                j += 1;
            }
            assert!(
                j < b.len() && (j == a.len() || a[j] < b[j]),
                "setting names must be unique and sorted"
            );
        }
        if let (Kind::Integer { min, max, .. }, Value::Integer(value)) =
            (&entry.kind, &entry.default)
        {
            assert!(
                *min <= *value && *value <= *max,
                "default outside setting range"
            );
        }
        i += 1;
    }
}

settings! {
    Autocommit => autocommit: SessionDefault, Bool(true);
    CharacterSetClient => character_set_client: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetConnection => character_set_connection: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetDatabase => character_set_database: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetFilesystem => character_set_filesystem: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetResults => character_set_results: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetServer => character_set_server: SessionDefault, Charset(Some(CharacterSet::Utf8mb4));
    CharacterSetSystem => character_set_system: ReadOnly, Charset(Some(CharacterSet::Utf8mb4));
    CollationConnection => collation_connection: SessionDefault, Collation(TextCollation::DEFAULT);
    CollationDatabase => collation_database: SessionDefault, Collation(TextCollation::DEFAULT);
    CollationServer => collation_server: SessionDefault, Collation(TextCollation::DEFAULT);
    DataDirectory => data_directory: Bootstrap, Text(Cow::Borrowed("store"));
    DefaultCollationForUtf8mb4 => default_collation_for_utf8mb4: SessionDefault, Collation(TextCollation::DEFAULT);
    Ipv6 => ipv6: Restart, Bool(false);
    MaintenanceIntervalMs => maintenance_interval_ms: Dynamic, Integer(10_000) { min: 1, max: 86_400_000, bytes: false };
    MaintenanceWorkers => maintenance_workers: Dynamic, Integer(4) { min: 1, max: 64, bytes: false };
    MaxSyslogFileCount => max_syslog_file_count: Restart, Integer(2) { min: 0, max: u64::MAX, bytes: false };
    MaxSyslogFileSize => max_syslog_file_size: Restart, Integer(256 << 20) { min: 1, max: u64::MAX, bytes: true };
    NcharacterSetConnection => ncharacter_set_connection: SessionDefault, Charset(None);
    QueryTimeout => ob_query_timeout: SessionDefault, Integer(10_000_000) { min: 1, max: i64::MAX as u64, bytes: false };
    TransactionLockTimeout => ob_trx_lock_timeout: SessionDefault, Signed(-1);
    TransactionTimeout => ob_trx_timeout: SessionDefault, Signed(86_400_000_000);
    Port => port: Restart, Integer(5432) { min: 1, max: 65535, bytes: false };
    SyslogLevel => syslog_level: Dynamic, Text(Cow::Borrowed("INFO"));
    TransactionIsolation => transaction_isolation: SessionDefault, Isolation(Isolation::RepeatableRead);
    TransactionReadOnly => transaction_read_only: SessionDefault, Bool(false);
    Version => version: ReadOnly, Text(Cow::Borrowed("8.0.0-seekdb"));
    VersionComment => version_comment: ReadOnly, Text(Cow::Borrowed("SeekDB"));
}

impl Key {
    pub fn all() -> impl Iterator<Item = Self> {
        CATALOG.iter().map(|definition| definition.key)
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        CATALOG
            .binary_search_by(|entry| {
                entry
                    .name
                    .bytes()
                    .cmp(name.iter().map(u8::to_ascii_lowercase))
            })
            .ok()
            .map(|index| CATALOG[index].key)
    }

    fn definition(self) -> &'static Definition {
        &CATALOG[self as usize]
    }

    pub fn name(self) -> &'static str {
        self.definition().name
    }

    pub fn session(self) -> bool {
        self.definition().mode == Mode::SessionDefault
    }

    pub fn is_collation(self) -> bool {
        matches!(self.definition().kind, Kind::Collation)
    }

    pub fn context(self) -> &'static str {
        match self.definition().mode {
            Mode::ReadOnly => "internal",
            Mode::Bootstrap | Mode::Restart => "postmaster",
            Mode::Dynamic => "sighup",
            Mode::SessionDefault => "user",
        }
    }

    pub fn vartype(self) -> &'static str {
        match self.definition().kind {
            Kind::Bool => "bool",
            Kind::Signed | Kind::Integer { .. } => "integer",
            Kind::Isolation | Kind::Collation | Kind::Charset => "enum",
            Kind::Text => "string",
        }
    }

    pub fn restart(self) -> bool {
        matches!(self.definition().mode, Mode::Restart | Mode::Bootstrap)
    }

    pub fn require_writable(self, startup: bool) -> io::Result<()> {
        if self.definition().mode == Mode::ReadOnly
            || (!startup && self.definition().mode == Mode::Bootstrap)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is read-only in this scope", self.name()),
            ));
        }
        Ok(())
    }

    pub(crate) fn default_value(self) -> &'static Value {
        &self.definition().default
    }

    pub fn parse(self, text: &str) -> io::Result<Value> {
        if self == Self::DataDirectory && text.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty data_directory",
            ));
        }
        if self == Self::SyslogLevel {
            text.parse::<logger::Filter>()?;
        }
        self.definition().kind.parse(text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid value for {}", self.name()),
            )
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
}

impl Isolation {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadCommitted => "READ-COMMITTED",
            Self::RepeatableRead => "REPEATABLE-READ",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Bool(bool),
    Signed(i64),
    Charset(Option<CharacterSet>),
    Collation(TextCollation),
    Integer(u64),
    Isolation(Isolation),
    Text(Cow<'static, str>),
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Charset(None) => formatter.write_str("NULL"),
            Self::Charset(Some(charset)) => formatter.write_str(charset.sql_name()),
            Self::Collation(rule) => formatter.write_str(rule.sql_name()),
            Self::Signed(value) => value.fmt(formatter),
            Self::Bool(value) => value.fmt(formatter),
            Self::Integer(value) => value.fmt(formatter),
            Self::Isolation(value) => formatter.write_str(value.name()),
            Self::Text(value) => formatter.write_str(value),
        }
    }
}

const CAPACITY_UNITS: &[(&str, u64)] = &[
    ("", 1),
    ("b", 1),
    ("byte", 1),
    ("k", 1 << 10),
    ("kb", 1 << 10),
    ("m", 1 << 20),
    ("mb", 1 << 20),
    ("g", 1 << 30),
    ("gb", 1 << 30),
    ("t", 1 << 40),
    ("tb", 1 << 40),
    ("p", 1 << 50),
    ("pb", 1 << 50),
];

fn parse_capacity(text: &str) -> Option<u64> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(end);
    let amount = digits.parse::<u64>().ok()?;
    let (_, multiplier) = CAPACITY_UNITS
        .iter()
        .find(|(unit, _)| unit.eq_ignore_ascii_case(suffix))?;
    amount.checked_mul(*multiplier)
}

enum Kind {
    Bool,
    Signed,
    Charset,
    Collation,
    Integer { min: u64, max: u64, bytes: bool },
    Isolation,
    Text,
}

impl Kind {
    fn parse(&self, text: &str) -> Option<Value> {
        Some(match *self {
            Self::Bool => Value::Bool(match text.to_ascii_lowercase().as_str() {
                "true" | "on" | "1" => true,
                "false" | "off" | "0" => false,
                _ => return None,
            }),
            // The PostgreSQL connection and database use UTF-8.
            Self::Charset => Value::Charset(Some(
                CharacterSet::from_sql_name(text.as_bytes())
                    .filter(|charset| *charset == CharacterSet::Utf8mb4)?,
            )),
            Self::Collation => Value::Collation(
                TextCollation::from_sql_name(text.as_bytes())
                    .filter(|rule| rule.charset() == CharacterSet::Utf8mb4)?,
            ),
            Self::Signed => Value::Signed(text.parse().ok()?),
            Self::Integer { min, max, bytes } => {
                let value = if bytes {
                    parse_capacity(text)?
                } else {
                    text.parse().ok()?
                };
                Value::Integer((min..=max).contains(&value).then_some(value)?)
            }
            Self::Isolation => {
                Value::Isolation(match text.to_ascii_uppercase().replace(' ', "-").as_str() {
                    "READ-COMMITTED" => Isolation::ReadCommitted,
                    "REPEATABLE-READ" => Isolation::RepeatableRead,
                    _ => return None,
                })
            }
            Self::Text => {
                if text.len() > 65535 || text.chars().any(char::is_control) {
                    return None;
                }
                Value::Text(Cow::Owned(text.to_owned()))
            }
        })
    }
}

#[derive(Clone, Default)]
pub struct Settings(BTreeMap<Key, Value>);

impl Settings {
    pub(crate) fn from_values(values: BTreeMap<Key, Value>) -> Self {
        Self(values)
    }

    pub fn get(&self, key: Key) -> &Value {
        self.find(key).unwrap_or_else(|| key.default_value())
    }

    fn find(&self, key: Key) -> Option<&Value> {
        self.0.get(&key)
    }

    pub fn boolean(&self, key: Key) -> bool {
        let Value::Bool(value) = self.get(key) else {
            panic!("{} is not boolean", key.name())
        };
        *value
    }

    pub fn integer(&self, key: Key) -> u64 {
        let Value::Integer(value) = self.get(key) else {
            panic!("{} is not an integer", key.name())
        };
        *value
    }

    pub fn text(&self, key: Key) -> &str {
        let Value::Text(value) = self.get(key) else {
            panic!("{} is not text", key.name());
        };
        value
    }

    pub fn isolation(&self) -> Isolation {
        let Value::Isolation(value) = self.get(Key::TransactionIsolation) else {
            unreachable!()
        };
        *value
    }

    pub fn port(&self) -> u16 {
        self.integer(Key::Port)
            .try_into()
            .expect("validated port")
    }

    pub fn socket_address(&self) -> SocketAddr {
        if self.boolean(Key::Ipv6) {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, self.port()))
        } else {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.port()))
        }
    }

    pub(crate) fn set(&mut self, key: Key, value: Value) {
        self.0.insert(key, value);
    }
}

pub struct SessionSettings {
    inherited: Arc<Snapshot>,
    overrides: Settings,
}

impl SessionSettings {
    pub fn inherit(global: Arc<Snapshot>) -> Self {
        Self {
            inherited: global,
            overrides: Settings::default(),
        }
    }

    pub fn source(&self, key: Key, global: &Snapshot) -> &'static str {
        if self.overrides.find(key).is_some() {
            "session"
        } else if key.session() {
            self.inherited.source(key)
        } else {
            global.source(key)
        }
    }

    pub fn get(&self, key: Key) -> Option<&Value> {
        key.session().then(|| {
            self.overrides
                .find(key)
                .unwrap_or_else(|| self.inherited.effective.get(key))
        })
    }

    pub fn boolean(&self, key: Key) -> bool {
        let Some(Value::Bool(value)) = self.get(key) else {
            unreachable!("{} is not a session boolean", key.name())
        };
        *value
    }

    pub fn isolation(&self) -> Isolation {
        let Some(Value::Isolation(value)) = self.get(Key::TransactionIsolation) else {
            unreachable!()
        };
        *value
    }

    pub fn connection_collation(&self) -> TextCollation {
        let Some(Value::Collation(rule)) = self.get(Key::CollationConnection) else {
            unreachable!("collation_connection requires a text collation")
        };
        *rule
    }

    pub fn set_names(&mut self, rule: TextCollation) {
        for key in [
            Key::CharacterSetClient,
            Key::CharacterSetConnection,
            Key::CharacterSetResults,
        ] {
            self.overrides.set(key, Value::Charset(Some(rule.charset())));
        }
        self.overrides
            .set(Key::CollationConnection, Value::Collation(rule));
    }

    pub fn set(&mut self, key: Key, value: Value) {
        assert!(key.session(), "{} has no session value", key.name());
        if let (Key::CharacterSetConnection, Value::Charset(Some(charset))) = (key, &value) {
            // Assigning the connection character set restores its default rule.
            self.overrides.set(
                Key::CollationConnection,
                Value::Collation(charset.default_collation()),
            );
        }
        self.overrides.set(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charset_settings_accept_names_and_reject_numeric_collations() {
        for key in Key::all() {
            if !matches!(key.definition().kind, Kind::Charset | Kind::Collation) {
                continue;
            }
            let default = key.default_value();
            if *default == Value::Charset(None) {
                assert_eq!(crate::Input::Null.parse(key).unwrap(), Value::Charset(None));
            } else {
                assert_eq!(key.parse(&default.to_string()).unwrap(), *default);
            }
            for input in [
                "binary",
                "63",
                "latin1",
                "8",
                "45",
                "46",
                "224",
                "utf8mb4_general_ci",
                "utf8mb4_unicode_ci",
                "utf8mb4_bin",
                "utf8mb4_name_case",
                "utf8_unicode_ci",
            ] {
                assert!(key.parse(input).is_err(), "{} accepted {input}", key.name());
            }
        }
        for name in ["utf8", "utf8mb3", "UTF8MB4"] {
            assert_eq!(
                Key::CharacterSetClient.parse(name).unwrap(),
                Value::Charset(Some(CharacterSet::Utf8mb4))
            );
        }
        for name in ["c", "C"] {
            assert_eq!(
                Key::CollationConnection.parse(name).unwrap(),
                Value::Collation(TextCollation::C)
            );
        }
        assert_eq!(crate::Input::Null.parse(Key::CharacterSetResults).unwrap(), Value::Charset(None));
    }

    #[test]
    fn a_registered_variable_inherits_and_is_owned_by_each_session() {
        let key = Key::TransactionReadOnly;
        let mut global = Arc::new(Snapshot::default());
        let mut first = SessionSettings::inherit(Arc::clone(&global));
        Arc::make_mut(&mut global)
            .effective
            .set(key, key.parse("on").unwrap());
        let second = SessionSettings::inherit(global);

        assert!(!first.boolean(key));
        assert!(second.boolean(key));
        first.set(Key::Autocommit, Value::Bool(false));
        assert!(!first.boolean(Key::Autocommit));
        assert!(second.boolean(Key::Autocommit));
        assert!(first.get(Key::Port).is_none());
    }
}
