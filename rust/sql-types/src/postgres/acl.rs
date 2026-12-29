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

//! Text representation shared by aclitem input and catalog ACL columns.

use std::fmt;

fn name(input: &mut &str) -> Result<String, &'static str> {
    let mut text = String::new();
    let mut quoted = false;
    *input = input.trim_start();
    while let Some(c) = input.chars().next() {
        if c == '"' {
            *input = &input[1..];
            if quoted && input.starts_with('"') {
                text.push('"');
                *input = &input[1..];
            } else {
                quoted = !quoted;
            }
        } else if quoted || !c.is_ascii() || c.is_ascii_alphanumeric() || c == '_' {
            text.push(c);
            *input = &input[c.len_utf8()..];
        } else {
            break;
        }
        if text.len() > 63 {
            return Err("identifier too long");
        }
    }
    if quoted {
        return Err("unterminated quoted identifier");
    }
    *input = input.trim_start();
    Ok(text)
}

fn write_name(f: &mut fmt::Formatter<'_>, name: &str) -> fmt::Result {
    if name
        .bytes()
        .any(|b| !b.is_ascii_alphanumeric() && b != b'_')
    {
        write!(f, r#""{}""#, name.replace('"', "\"\""))
    } else {
        f.write_str(name)
    }
}

/// ACL mode characters in PostgreSQL output order.
const RIGHTS: &str = "arwdDxtXUCTcsAm";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Privileges(u16);

impl Privileges {
    pub const INSERT: Self = Self(1);
    pub const SELECT: Self = Self(1 << 1);
    pub const UPDATE: Self = Self(1 << 2);
    pub const DELETE: Self = Self(1 << 3);
    pub const TRUNCATE: Self = Self(1 << 4);
    pub const REFERENCES: Self = Self(1 << 5);
    pub const TRIGGER: Self = Self(1 << 6);
    pub const EXECUTE: Self = Self(1 << 7);
    pub const USAGE: Self = Self(1 << 8);
    pub const CREATE: Self = Self(1 << 9);
    pub const TEMPORARY: Self = Self(1 << 10);
    pub const CONNECT: Self = Self(1 << 11);
    pub const SCHEMA: Self = Self::USAGE.union(Self::CREATE);
    pub const DATABASE: Self = Self::CREATE.union(Self::TEMPORARY).union(Self::CONNECT);
    pub const SET: Self = Self(1 << 12);
    pub const ALTER_SYSTEM: Self = Self(1 << 13);
    pub const MAINTAIN: Self = Self(1 << 14);
    pub const COLUMN: Self = Self::INSERT.union(Self::SELECT).union(Self::UPDATE).union(Self::REFERENCES);
    pub const TABLE: Self = Self::INSERT.union(Self::SELECT).union(Self::UPDATE)
        .union(Self::DELETE).union(Self::TRUNCATE).union(Self::REFERENCES)
        .union(Self::TRIGGER).union(Self::MAINTAIN);
    pub const SEQUENCE: Self = Self::SELECT.union(Self::UPDATE).union(Self::USAGE);

    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "insert" => Self::INSERT,
            "select" => Self::SELECT,
            "update" => Self::UPDATE,
            "delete" => Self::DELETE,
            "truncate" => Self::TRUNCATE,
            "references" => Self::REFERENCES,
            "trigger" => Self::TRIGGER,
            "usage" => Self::USAGE,
            "create" => Self::CREATE,
            "execute" => Self::EXECUTE,
            "temp" | "temporary" => Self::TEMPORARY,
            "connect" => Self::CONNECT,
            "maintain" => Self::MAINTAIN,
            _ => return None,
        })
    }

    /// SQL privilege names in the same bit order as RIGHTS.
    pub fn entries(self) -> impl Iterator<Item = (Self, &'static str)> {
        const NAMES: [&str; RIGHTS.len()] = [
            "INSERT", "SELECT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES",
            "TRIGGER", "EXECUTE", "USAGE", "CREATE", "TEMPORARY", "CONNECT",
            "SET", "ALTER SYSTEM", "MAINTAIN",
        ];
        NAMES.into_iter().enumerate().filter_map(move |(i, name)| {
            let mode = Self(1 << i);
            self.contains(mode).then_some((mode, name))
        })
    }

    pub fn count(self) -> u32 {
        self.0.count_ones()
    }

    pub fn contains(self, required: Self) -> bool {
        self.intersection(required) == required
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AclItem {
    /// The empty grantee denotes PUBLIC.
    pub grantee: String,
    pub grantor: String,
    pub rights: Privileges,
    pub options: Privileges,
}

impl std::str::FromStr for AclItem {
    type Err = &'static str;

    fn from_str(mut input: &str) -> Result<Self, Self::Err> {
        let mut grantee = name(&mut input)?;
        if !input.starts_with('=') && matches!(grantee.as_str(), "group" | "user") {
            grantee = name(&mut input)?;
            if grantee.is_empty() {
                return Err("missing name");
            }
        }
        input = input.strip_prefix('=').ok_or(r#"missing "=" sign"#)?;
        let mut rights = Privileges::default();
        let mut options = Privileges::default();
        let mut previous = Privileges::default();
        while let Some(&c) = input.as_bytes().first() {
            if c == b'*' {
                options = options.union(previous);
            } else if let Some(slot) = RIGHTS.as_bytes().iter().position(|&v| v == c) {
                previous = Privileges(1 << slot);
                rights = rights.union(previous);
            } else if c.is_ascii_alphabetic() {
                return Err(r#"invalid mode character: must be one of "arwdDxtXUCTcsAm""#);
            } else {
                break;
            }
            input = &input[1..];
        }
        let grantor = if let Some(rest) = input.strip_prefix('/') {
            input = rest;
            let role = name(&mut input)?;
            if role.is_empty() {
                return Err(r#"a name must follow the "/" sign"#);
            }
            role
        } else {
            "root".into()
        };
        if !input.trim().is_empty() {
            return Err("extra garbage at the end of the ACL specification");
        }
        Ok(Self {
            grantee,
            grantor,
            rights,
            options,
        })
    }
}

impl fmt::Display for AclItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_name(f, &self.grantee)?;
        f.write_str("=")?;
        for (index, c) in RIGHTS.chars().enumerate() {
            let mode = Privileges(1 << index);
            if !self.rights.intersection(mode).is_empty() {
                write!(f, "{c}")?;
                if !self.options.intersection(mode).is_empty() {
                    f.write_str("*")?;
                }
            }
        }
        f.write_str("/")?;
        write_name(f, &self.grantor)
    }
}
