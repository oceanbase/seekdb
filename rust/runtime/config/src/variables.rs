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
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

pub use sql_decimal::Decimal;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key(&'static str);

impl Key {
    pub const PORT: Self = Self("port");
    pub const MYSQL_PORT: Self = Self("mysql_port");
    pub const LISTEN_ADDRESS: Self = Self("listen_address");
    pub const AUTOCOMMIT: Self = Self("autocommit");
    pub const TRANSACTION_ISOLATION: Self = Self("transaction_isolation");
    pub const TRANSACTION_READ_ONLY: Self = Self("transaction_read_only");
    pub const MAINTENANCE_INTERVAL_MS: Self = Self("maintenance_interval_ms");

    pub fn all() -> impl Iterator<Item = Self> {
        DEFINITIONS
            .iter()
            .chain(CATALOG)
            .map(|definition| definition.key)
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        if let Some(native) = DEFINITIONS
            .iter()
            .find(|entry| entry.key.0.as_bytes().eq_ignore_ascii_case(name))
        {
            return Some(native.key);
        }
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

    /// The listener exposes both names through the same stored value.
    pub(crate) fn storage_key(self) -> Self {
        match self {
            Self::MYSQL_PORT => Self::PORT,
            _ => self,
        }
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
        DEFINITIONS
            .iter()
            .find(|definition| definition.key == self)
            .unwrap_or_else(|| {
                &CATALOG[CATALOG
                    .binary_search_by_key(&self, |entry| entry.key)
                    .expect("registered variable")]
            })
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

impl Definition {
    const fn port(key: Key) -> Self {
        Self::global(
            key,
            Kind::Integer {
                min: 1,
                max: u16::MAX as u64,
            },
            Value::Integer(2881),
            true,
        )
    }

    const fn parameter(
        key: Key,
        kind: Kind,
        default: Value,
        access: Access,
        restart: bool,
    ) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::Global,
            access,
            allows_null: false,
            restart,
        }
    }

    const fn global(key: Key, kind: Kind, default: Value, restart: bool) -> Self {
        Self::parameter(key, kind, default, Access::ReadWrite, restart)
    }

    const fn inherited(key: Key, kind: Kind, default: Value) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::GlobalAndSession,
            access: Access::ReadWrite,
            allows_null: false,
            restart: false,
        }
    }
    const fn session(key: Key, kind: Kind, default: Value) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::Session,
            access: Access::ReadWrite,
            allows_null: false,
            restart: false,
        }
    }
    const fn catalog(
        key: Key,
        kind: Kind,
        default: Value,
        scope: Scope,
        access: Access,
        allows_null: bool,
    ) -> Self {
        Self {
            key,
            kind,
            default,
            scope,
            access,
            allows_null,
            restart: false,
        }
    }
}

const DEFINITIONS: &[Definition] = &[
    Definition::port(Key::PORT),
    Definition::global(
        Key::LISTEN_ADDRESS,
        Kind::Address,
        Value::Address(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        true,
    ),
    Definition::inherited(Key::AUTOCOMMIT, Kind::Bool, Value::Bool(true)),
    Definition::inherited(
        Key::TRANSACTION_ISOLATION,
        Kind::Isolation,
        Value::Isolation(Isolation::RepeatableRead),
    ),
    Definition::inherited(Key::TRANSACTION_READ_ONLY, Kind::Bool, Value::Bool(false)),
    Definition::global(
        Key::MAINTENANCE_INTERVAL_MS,
        Kind::Integer {
            min: 1,
            max: 86_400_000,
        },
        Value::Integer(1000),
        false,
    ),
    Definition::inherited(
        Key("sql_mode"),
        Kind::Text { max_bytes: 4096 },
        Value::Text(Cow::Borrowed("")),
    ),
    Definition::inherited(
        Key("time_zone"),
        Kind::Text { max_bytes: 64 },
        Value::Text(Cow::Borrowed("+08:00")),
    ),
    Definition::inherited(
        Key("ob_query_timeout"),
        Kind::Integer {
            min: 1,
            max: i64::MAX as u64,
        },
        Value::Integer(10_000_000),
    ),
    Definition::session(
        Key("last_insert_id"),
        Kind::Integer {
            min: 0,
            max: u64::MAX,
        },
        Value::Integer(0),
    ),
    Definition::catalog(
        Key("version"),
        Kind::Text { max_bytes: 64 },
        Value::Text(Cow::Borrowed("8.0.0-seekdb")),
        Scope::Global,
        Access::ReadOnly,
        false,
    ),
    Definition::catalog(
        Key("version_comment"),
        Kind::Text { max_bytes: 64 },
        Value::Text(Cow::Borrowed("SeekDB")),
        Scope::Global,
        Access::ReadOnly,
        false,
    ),
];

include!("variable_catalog.rs");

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
        self.0.get(&key.storage_key())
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

    pub fn isolation(&self) -> Isolation {
        let Value::Isolation(value) = self.get(Key::TRANSACTION_ISOLATION) else {
            unreachable!()
        };
        *value
    }

    pub fn port(&self) -> u16 {
        self.integer(Key::MYSQL_PORT)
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
        self.0.insert(key.storage_key(), value);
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

    pub fn set(&mut self, key: Key, value: Value) {
        assert!(key.session(), "{} has no session value", key.name());
        self.overrides.set(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(first.get(Key::PORT).is_none());
    }
}
