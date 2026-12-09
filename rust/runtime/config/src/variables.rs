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

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key(&'static str);

impl Key {
    pub const PORT: Self = Self("port");
    pub const LISTEN_ADDRESS: Self = Self("listen_address");
    pub const AUTOCOMMIT: Self = Self("autocommit");
    pub const TRANSACTION_ISOLATION: Self = Self("transaction_isolation");
    pub const TRANSACTION_READ_ONLY: Self = Self("transaction_read_only");
    pub const MAINTENANCE_INTERVAL_MS: Self = Self("maintenance_interval_ms");

    pub fn all() -> impl Iterator<Item = Self> {
        DEFINITIONS.iter().map(|definition| definition.key)
    }

    pub fn named(name: &[u8]) -> Option<Self> {
        Self::all().find(|key| key.name().as_bytes().eq_ignore_ascii_case(name))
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
            .expect("registered variable")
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
    Bool(bool),
    Integer(u64),
    Address(IpAddr),
    Isolation(Isolation),
    Text(Cow<'static, str>),
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(value) => value.fmt(formatter),
            Self::Integer(value) => value.fmt(formatter),
            Self::Address(value) => value.fmt(formatter),
            Self::Isolation(value) => formatter.write_str(value.name()),
            Self::Text(value) => formatter.write_str(value),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Integer { min: u64, max: u64 },
    Address,
    Isolation,
    Text { max_bytes: usize },
}

impl Kind {
    fn parse(self, text: &str) -> Option<Value> {
        Some(match self {
            Self::Bool => Value::Bool(match text.to_ascii_lowercase().as_str() {
                "true" | "on" | "1" => true,
                "false" | "off" | "0" => false,
                _ => return None,
            }),
            Self::Integer { min, max } => Value::Integer(
                text.parse()
                    .ok()
                    .filter(|value| (min..=max).contains(value))?,
            ),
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

struct Definition {
    key: Key,
    kind: Kind,
    default: Value,
    scope: Scope,
    restart: bool,
}

impl Definition {
    const fn global(key: Key, kind: Kind, default: Value, restart: bool) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::Global,
            restart,
        }
    }

    const fn inherited(key: Key, kind: Kind, default: Value) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::GlobalAndSession,
            restart: false,
        }
    }
    const fn session(key: Key, kind: Kind, default: Value) -> Self {
        Self {
            key,
            kind,
            default,
            scope: Scope::Session,
            restart: false,
        }
    }
}

const DEFINITIONS: &[Definition] = &[
    Definition::global(
        Key::PORT,
        Kind::Integer {
            min: 1,
            max: u16::MAX as u64,
        },
        Value::Integer(2881),
        true,
    ),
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
];

#[derive(Default)]
pub struct Settings(BTreeMap<Key, Value>);

impl Settings {
    pub fn get(&self, key: Key) -> &Value {
        self.find(key).unwrap_or(&key.definition().default)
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

    pub fn isolation(&self) -> Isolation {
        let Value::Isolation(value) = self.get(Key::TRANSACTION_ISOLATION) else {
            unreachable!()
        };
        *value
    }

    pub fn port(&self) -> u16 {
        self.integer(Key::PORT).try_into().expect("validated port")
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

pub struct SessionSettings(Settings);

impl SessionSettings {
    pub fn inherit(global: &Settings) -> Self {
        Self(Settings(
            Key::all()
                .filter(|key| key.session())
                .map(|key| (key, global.get(key).clone()))
                .collect(),
        ))
    }

    pub fn get(&self, key: Key) -> Option<&Value> {
        self.0.find(key)
    }

    pub fn boolean(&self, key: Key) -> bool {
        debug_assert!(key.session());
        self.0.boolean(key)
    }

    pub fn isolation(&self) -> Isolation {
        self.0.isolation()
    }

    pub fn set(&mut self, key: Key, value: Value) {
        assert!(key.session(), "{} has no session value", key.name());
        self.0.set(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_variable_inherits_and_is_owned_by_each_session() {
        let key = Key::named(b"time_zone").unwrap();
        let mut global = Settings::default();
        let mut first = SessionSettings::inherit(&global);
        global.set(key, key.parse("+00:00").unwrap());
        let second = SessionSettings::inherit(&global);

        assert_eq!(first.get(key).unwrap().to_string(), "+08:00");
        assert_eq!(second.get(key).unwrap().to_string(), "+00:00");
        first.set(key, key.parse("+05:30").unwrap());
        assert_eq!(first.get(key).unwrap().to_string(), "+05:30");
        assert_eq!(second.get(key).unwrap().to_string(), "+00:00");
        assert!(first.get(Key::PORT).is_none());
    }
}
