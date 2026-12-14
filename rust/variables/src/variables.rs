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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

use charset::{CharacterSet, TextCollation};
pub use values::Decimal;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key(&'static str);

impl Key {
    pub const CHARACTER_SET_CLIENT: Self = Self("character_set_client");
    pub const CHARACTER_SET_CONNECTION: Self = Self("character_set_connection");
    pub const CHARACTER_SET_RESULTS: Self = Self("character_set_results");
    pub const COLLATION_CONNECTION: Self = Self("collation_connection");
    pub const PG_PORT: Self = Self("pg_port");
    pub const VERSION: Self = Self("version");
    pub const VERSION_COMMENT: Self = Self("version_comment");
    pub const LISTEN_ADDRESS: Self = Self("listen_address");
    pub const AUTOCOMMIT: Self = Self("autocommit");
    pub const TRANSACTION_ISOLATION: Self = Self("transaction_isolation");
    pub const TRANSACTION_READ_ONLY: Self = Self("transaction_read_only");
    pub const MAINTENANCE_INTERVAL_MS: Self = Self("maintenance_interval_ms");
    pub const MAINTENANCE_WORKERS: Self = Self("maintenance_workers");

    pub fn all() -> impl Iterator<Item = Self> {
        CATALOG.iter().map(|definition| definition.key)
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        CATALOG
            .binary_search_by(|entry| {
                entry
                    .key
                    .0
                    .bytes()
                    .cmp(name.iter().map(u8::to_ascii_lowercase))
            })
            .ok()
            .map(|index| CATALOG[index].key)
    }

    pub fn name(self) -> &'static str {
        self.0
    }

    pub fn global(self) -> bool {
        self.definition().scope != Scope::Session
    }

    pub fn session(self) -> bool {
        self.definition().scope != Scope::Global
    }

    pub(crate) fn is_collation(self) -> bool {
        matches!(self.definition().kind, Kind::Collation)
    }

    pub(crate) fn require_global(self) -> io::Result<()> {
        if self.global() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is session-only", self.name()),
            ))
        }
    }

    pub(crate) fn restart(self) -> bool {
        self.definition().restart
    }

    fn definition(self) -> &'static Definition {
        &CATALOG[CATALOG
            .binary_search_by_key(&self, |entry| entry.key)
            .expect("registered variable")]
    }

    pub fn require_writable(self, session: bool) -> io::Result<()> {
        if !session {
            self.require_global()?;
        }
        let access = self.definition().access;
        if matches!(access, Access::ReadOnly | Access::StartupOnly)
            || (session && access == Access::SessionReadOnly)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is read-only in this scope", self.name()),
            ));
        }
        Ok(())
    }

    pub(crate) fn require_configurable(self) -> io::Result<()> {
        if self.definition().access == Access::StartupOnly {
            self.require_global()
        } else {
            self.require_writable(false)
        }
    }

    pub(crate) fn default_value(self) -> &'static Value {
        &self.definition().default
    }

    pub fn null(self) -> io::Result<Value> {
        if self.definition().allows_null {
            Ok(Value::Null)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} does not accept NULL", self.name()),
            ))
        }
    }

    pub fn parse(self, text: &str) -> io::Result<Value> {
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
    Null,
    Bool(bool),
    Charset(CharacterSet),
    Collation(TextCollation),
    Signed(i64),
    Integer(u64),
    DurationMicros(u64),
    Decimal(Cow<'static, str>),
    Address(IpAddr),
    Isolation(Isolation),
    Text(Cow<'static, str>),
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => formatter.write_str("NULL"),
            // SHOW VARIABLES and the system views expose numeric catalog codes.
            Self::Charset(charset) => charset.sql_name().fmt(formatter),
            Self::Collation(rule) => rule.sql_name().fmt(formatter),
            Self::Signed(value) => value.fmt(formatter),
            Self::Decimal(value) => formatter.write_str(value),
            Self::Bool(value) => value.fmt(formatter),
            Self::Integer(value) => value.fmt(formatter),
            Self::DurationMicros(value) => write!(formatter, "{value}us"),
            Self::Address(value) => value.fmt(formatter),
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

const DURATION_UNITS: &[(&str, u64)] = &[
    ("us", 1),
    ("ms", 1_000),
    ("", 1_000_000),
    ("s", 1_000_000),
    ("m", 60_000_000),
    ("h", 3_600_000_000),
    ("d", 86_400_000_000),
];

fn parse_quantity(text: &str, units: &[(&str, u64)], min: u64, max: u64) -> Option<u64> {
    let text = text.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(end);
    let amount = digits.parse::<u64>().ok()?;
    let (_, multiplier) = units
        .iter()
        .find(|(unit, _)| unit.eq_ignore_ascii_case(suffix))?;
    let value = amount.checked_mul(*multiplier)?;
    (min..=max).contains(&value).then_some(value)
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Charset,
    Collation,
    Signed {
        min: i64,
        max: i64,
    },
    Integer {
        min: u64,
        max: u64,
    },
    Capacity {
        min: u64,
        max: u64,
    },
    Duration {
        min: u64,
        max: u64,
    },
    Decimal {
        min: Option<&'static str>,
        max: Option<&'static str>,
    },
    Enum(&'static [&'static str]),
    Address,
    Isolation,
    Text {
        max_bytes: usize,
    },
}

impl Kind {
    fn parse(self, text: &str) -> Option<Value> {
        Some(match self {
            Self::Bool => Value::Bool(match text.to_ascii_lowercase().as_str() {
                "true" | "on" | "1" => true,
                "false" | "off" | "0" => false,
                _ => return None,
            }),
            Self::Charset => Value::Charset(CharacterSet::from_sql_name(text.as_bytes())?),
            Self::Collation => Value::Collation(TextCollation::from_sql_name(text.as_bytes())?),
            Self::Signed { min, max } => Value::Signed(
                text.parse()
                    .ok()
                    .filter(|value| (min..=max).contains(value))?,
            ),
            Self::Decimal { min, max } => {
                let value = Decimal::from_sql_text(text.as_bytes()).ok()?;
                if min.is_some_and(|min| {
                    value
                        .compare(&Decimal::from_sql_text(min.as_bytes()).expect("decimal minimum"))
                        .is_lt()
                }) || max.is_some_and(|max| {
                    value
                        .compare(&Decimal::from_sql_text(max.as_bytes()).expect("decimal maximum"))
                        .is_gt()
                }) {
                    return None;
                }
                Value::Decimal(Cow::Owned(value.to_sql_text()))
            }
            Self::Enum(choices) => {
                let choice = choices
                    .iter()
                    .find(|choice| choice.eq_ignore_ascii_case(text))
                    .or_else(|| {
                        text.parse::<usize>()
                            .ok()
                            .and_then(|index| choices.get(index))
                    })?;
                Value::Text(Cow::Borrowed(choice))
            }
            Self::Integer { min, max } => Value::Integer(
                text.parse()
                    .ok()
                    .filter(|value| (min..=max).contains(value))?,
            ),
            Self::Capacity { min, max } => {
                Value::Integer(parse_quantity(text, CAPACITY_UNITS, min, max)?)
            }
            Self::Duration { min, max } => {
                Value::DurationMicros(parse_quantity(text, DURATION_UNITS, min, max)?)
            }
            Self::Address => Value::Address(text.parse().ok()?),
            Self::Isolation => {
                Value::Isolation(match text.to_ascii_uppercase().replace(' ', "-").as_str() {
                    "READ-COMMITTED" => Isolation::ReadCommitted,
                    "REPEATABLE-READ" => Isolation::RepeatableRead,
                    _ => return None,
                })
            }
            Self::Text { max_bytes } => {
                if text.len() > max_bytes || text.chars().any(char::is_control) {
                    return None;
                }
                Value::Text(Cow::Owned(text.to_owned()))
            }
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Scope {
    Global,
    Session,
    GlobalAndSession,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Access {
    ReadWrite,
    ReadOnly,
    StartupOnly,
    SessionReadOnly,
}

struct Definition {
    key: Key,
    kind: Kind,
    default: Value,
    scope: Scope,
    access: Access,
    allows_null: bool,
    restart: bool,
}

include!(concat!(env!("OUT_DIR"), "/variable_catalog.rs"));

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
        let Value::Isolation(value) = self.get(Key::TRANSACTION_ISOLATION) else {
            unreachable!()
        };
        *value
    }

    pub fn port(&self) -> u16 {
        self.integer(Key::PG_PORT)
            .try_into()
            .expect("validated port")
    }

    pub fn socket_address(&self) -> std::net::SocketAddr {
        let Value::Address(address) = self.get(Key::LISTEN_ADDRESS) else {
            unreachable!()
        };
        std::net::SocketAddr::new(*address, self.port())
    }

    pub(crate) fn set(&mut self, key: Key, value: Value) {
        self.0.insert(key, value);
    }
}

pub struct SessionSettings {
    inherited: Arc<Settings>,
    overrides: Settings,
}

impl SessionSettings {
    pub fn inherit(global: Arc<Settings>) -> Self {
        Self {
            inherited: global,
            overrides: Settings::default(),
        }
    }

    pub fn get(&self, key: Key) -> Option<&Value> {
        key.session().then(|| {
            self.overrides
                .find(key)
                .unwrap_or_else(|| self.inherited.get(key))
        })
    }

    pub fn boolean(&self, key: Key) -> bool {
        let Some(Value::Bool(value)) = self.get(key) else {
            unreachable!("{} is not a session boolean", key.name())
        };
        *value
    }

    pub fn isolation(&self) -> Isolation {
        let Some(Value::Isolation(value)) = self.get(Key::TRANSACTION_ISOLATION) else {
            unreachable!()
        };
        *value
    }

    pub fn connection_collation(&self) -> TextCollation {
        let Some(Value::Collation(rule)) = self.get(Key::COLLATION_CONNECTION) else {
            unreachable!("collation_connection requires a text collation")
        };
        *rule
    }

    pub fn set_names(&mut self, rule: TextCollation) {
        for key in [
            Key::CHARACTER_SET_CLIENT,
            Key::CHARACTER_SET_CONNECTION,
            Key::CHARACTER_SET_RESULTS,
        ] {
            self.overrides.set(key, Value::Charset(rule.charset()));
        }
        self.overrides
            .set(Key::COLLATION_CONNECTION, Value::Collation(rule));
    }

    pub fn set(&mut self, key: Key, value: Value) {
        assert!(key.session(), "{} has no session value", key.name());
        if let (Key::CHARACTER_SET_CONNECTION, Value::Charset(charset)) = (key, &value) {
            // Assigning the connection character set restores its default rule.
            self.overrides.set(
                Key::COLLATION_CONNECTION,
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
            if *default == Value::Null {
                assert_eq!(key.null().unwrap(), Value::Null);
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
                Key::CHARACTER_SET_CLIENT.parse(name).unwrap(),
                Value::Charset(CharacterSet::Utf8mb4)
            );
        }
        for name in ["c", "C"] {
            assert_eq!(
                Key::COLLATION_CONNECTION.parse(name).unwrap(),
                Value::Collation(TextCollation::C)
            );
        }
        assert_eq!(Key::CHARACTER_SET_RESULTS.null().unwrap(), Value::Null);
    }

    #[test]
    fn a_registered_variable_inherits_and_is_owned_by_each_session() {
        let key = Key::named(b"time_zone").unwrap();
        let mut global = Arc::new(Settings::default());
        let mut first = SessionSettings::inherit(Arc::clone(&global));
        Arc::make_mut(&mut global).set(key, key.parse("+00:00").unwrap());
        let second = SessionSettings::inherit(global);

        assert_eq!(first.get(key).unwrap().to_string(), "+08:00");
        assert_eq!(second.get(key).unwrap().to_string(), "+00:00");
        first.set(key, key.parse("+05:30").unwrap());
        assert_eq!(first.get(key).unwrap().to_string(), "+05:30");
        assert_eq!(second.get(key).unwrap().to_string(), "+00:00");
        assert!(first.get(Key::PG_PORT).is_none());
    }
}
